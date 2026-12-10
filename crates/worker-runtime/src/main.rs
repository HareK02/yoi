// Worker-backed Runtime host service.
//
// This binary starts a Runtime command API with a real Worker execution backend.
// A Runtime service that cannot create and restore Workers is not available to the
// Workspace Browser.

use std::collections::VecDeque;
use std::env;
use std::error::Error;
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use worker_runtime::auth::RuntimeIdentityMaterial;
#[cfg(test)]
use worker_runtime::auth::decode_public_key;
use worker_runtime::error::RuntimeError;
use worker_runtime::fs_store::{FsRuntimeStore, FsRuntimeStoreOptions};
use worker_runtime::http_server::{
    RuntimeHttpServerConfig, RuntimeHttpServerError, RuntimeHttpStoreSelection,
    WorkspaceRuntimeHttpAuth,
};
use worker_runtime::worker_backend::{ProfileRuntimeWorkerFactory, WorkerRuntimeExecutionBackend};
use worker_runtime::working_directory::RuntimeGitMaterializer;
use worker_runtime::workspace_issuer::{
    FileWorkspaceClaimReplayProtection, MAX_WORKSPACE_ISSUER_TRUST_RECORDS,
    WorkspaceCapabilityVerifier, WorkspaceIssuerTrustError, WorkspaceIssuerTrustMutation,
    WorkspaceIssuerTrustRecord, WorkspaceIssuerTrustState, add_workspace_issuer_trust,
    replace_workspace_issuer_trust, revoke_workspace_issuer_trust,
    validate_workspace_issuer_trust_records,
};
use worker_runtime::workspace_request::RuntimeWorkspaceRequestClient;
use worker_runtime::{Runtime, RuntimeOptions};

mod connect;

fn main() -> ExitCode {
    let mut arguments = std::env::args().skip(1).collect::<Vec<_>>();
    if arguments.first().map(String::as_str) == Some("__repository-ssh") {
        arguments.remove(0);
        return match worker_runtime::working_directory::run_repository_ssh_client(&arguments) {
            Ok(status) => ExitCode::from(u8::try_from(status).unwrap_or(1)),
            Err(error) => {
                eprintln!("{error}");
                ExitCode::from(1)
            }
        };
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("yoi-runtime: {error}");
            if let ProcessError::Usage(_) = error {
                eprintln!();
                eprintln!("{}", usage());
                ExitCode::from(2)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

fn init_serve_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stdout)
        .with_ansi(false)
        .json()
        .flatten_event(true)
        .try_init();
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn run() -> Result<(), ProcessError> {
    let args = env::args().skip(1).collect::<Vec<_>>();
    if matches!(args.first().map(String::as_str), Some("init-config")) {
        return run_init_config_command(&args[1..]);
    }
    if matches!(args.first().map(String::as_str), Some("migrate")) {
        return run_migration_command(args);
    }
    if matches!(
        args.first().map(String::as_str),
        Some("identity" | "trust-workspace" | "connect")
    ) {
        return run_auth_command(args);
    }
    let Some(config) = parse_args(args)? else {
        println!("{}", usage());
        return Ok(());
    };
    init_serve_tracing();
    let workspace_http_auth = load_workspace_runtime_http_auth(&config)?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let command_host = prepare_command_host(&config).await?;
        let listener = tokio::net::TcpListener::bind(config.http.bind_addr).await?;
        let local_addr = listener.local_addr()?;
        let worker_runtime = build_runtime(&config, command_host)?;
        #[cfg(feature = "restore-checkpoints")]
        if let Some(checkpoint) = &config.test_restore_checkpoint {
            worker_runtime
                .install_test_restore_checkpoint(checkpoint.clone())
                .map_err(ProcessError::Runtime)?;
        }
        eprintln!(
            "yoi-runtime listening on {local_addr}; intended client is a trusted backend/proxy, not a browser"
        );
        let server = if let Some(workspace_auth) = workspace_http_auth {
            worker_runtime::http_server::serve_runtime_http_with_workspace_auth_shutdown(
                worker_runtime,
                listener,
                config.http.local_token,
                workspace_auth,
                shutdown_signal(),
            )
            .await
        } else {
            let local_token = config.http.local_token.ok_or_else(|| {
                ProcessError::auth(
                    "Runtime HTTP server requires Workspace issuer auth or --local-token".to_owned(),
                )
            })?;
            worker_runtime::http_server::serve_runtime_http_with_shutdown(
                worker_runtime,
                listener,
                Some(local_token),
                shutdown_signal(),
            )
            .await
        };
        server.map_err(ProcessError::from)
    })?;
    Ok(())
}

fn run_migration_command(mut args: Vec<String>) -> Result<(), ProcessError> {
    args.remove(0);
    let dry_run_index = args
        .iter()
        .position(|argument| argument == "--dry-run")
        .ok_or_else(|| ProcessError::usage("migrate currently requires --dry-run".to_string()))?;
    args.remove(dry_run_index);
    let explicit_runtime_id =
        if let Some(index) = args.iter().position(|argument| argument == "--runtime-id") {
            if index + 1 >= args.len() {
                return Err(ProcessError::usage(
                    "--runtime-id requires a value".to_string(),
                ));
            }
            let runtime_id = args.remove(index + 1);
            args.remove(index);
            Some(runtime_id)
        } else {
            None
        };
    let config = parse_args(args)?.ok_or_else(|| {
        ProcessError::usage("migrate requires a Runtime store configuration".to_string())
    })?;
    let root = match &config.http.store {
        RuntimeHttpStoreSelection::Fs { root } => root.clone(),
        RuntimeHttpStoreSelection::Memory => {
            return Err(ProcessError::usage(
                "migration dry-run requires the fs Runtime store".to_string(),
            ));
        }
        _ => {
            return Err(ProcessError::usage(
                "unsupported Runtime catalog store selection".to_string(),
            ));
        }
    };
    let persisted_runtime_id = read_runtime_auth_file(&runtime_auth_path(&config))?
        .identity
        .map(|identity| identity.identity_id);
    let runtime_id = match (persisted_runtime_id, explicit_runtime_id) {
        (Some(persisted), Some(explicit)) if persisted != explicit => {
            return Err(ProcessError::usage(format!(
                "--runtime-id {explicit} does not match persisted Runtime identity {persisted}"
            )));
        }
        (Some(persisted), _) => persisted,
        (None, Some(explicit)) if !explicit.is_empty() => explicit,
        (None, Some(_)) => {
            return Err(ProcessError::usage(
                "--runtime-id must not be empty".to_string(),
            ));
        }
        (None, None) => {
            return Err(ProcessError::usage(
                "migration dry-run requires a persisted Runtime identity or explicit --runtime-id"
                    .to_string(),
            ));
        }
    };
    let mut options = FsRuntimeStoreOptions::new(root).with_runtime_id(runtime_id);
    options.display_name = config.http.display_name.clone();
    let plan = FsRuntimeStore::migration_plan(&options).map_err(ProcessError::Runtime)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&plan)
            .map_err(|error| ProcessError::auth(format!("encode migration plan: {error}")))?
    );
    Ok(())
}

async fn prepare_command_host(
    config: &ProcessConfig,
) -> Result<Arc<workdir::CommandHost>, ProcessError> {
    let host_config = RuntimeProcessConfigFile::load(config.host_config_path.as_deref())
        .map_err(ProcessError::WorkerAdapter)?;
    let host = workdir::CommandHost::from_config(&host_config.workdir.command)
        .map_err(ProcessError::WorkerAdapter)?;
    host.validate_startup().await.map_err(|error| {
        let path = config
            .host_config_path
            .clone()
            .or_else(RuntimeProcessConfigFile::default_path);
        ProcessError::WorkerAdapter(format!(
            "{error}; host config: {}",
            path.map(|p| p.display().to_string())
                .unwrap_or_else(|| "<Yoi config directory>/runtime.toml".into())
        ))
    })?;
    Ok(host)
}

fn build_runtime(
    config: &ProcessConfig,
    command_host: Arc<workdir::CommandHost>,
) -> Result<Runtime, ProcessError> {
    let fs_paths = config.resolved_fs_paths();
    let runtime_store_dir = match &config.http.store {
        RuntimeHttpStoreSelection::Memory => fs_paths.runtime_dir.clone(),
        RuntimeHttpStoreSelection::Fs { root } => root.clone(),
        _ => fs_paths.runtime_dir.clone(),
    };
    let mut factory = ProfileRuntimeWorkerFactory::new(fs_paths.worker_dir.join("worker-root"))
        .with_runtime_store_dir(runtime_store_dir.clone());
    let runtime_auth = read_runtime_auth_file(&runtime_auth_path(config))?;
    let mut plugin_clients = std::collections::HashMap::new();
    if let Some(identity) = runtime_auth.identity.clone() {
        factory = factory.with_remote_worker_mutation_identity(identity);
    }
    if let Some(identity) = runtime_auth.identity.as_ref() {
        for issuer in runtime_auth
            .workspace_issuers
            .iter()
            .filter(|issuer| issuer.state == WorkspaceIssuerTrustState::Active)
        {
            let client = RuntimeWorkspaceRequestClient::new(
                issuer.workspace_id.clone(),
                issuer.backend_url.clone(),
                identity.identity_id.clone(),
            )
            .with_runtime_request_source(identity, issuer.backend_url.clone());
            plugin_clients.insert(issuer.workspace_id.clone(), client.clone());
            factory = factory.with_workspace_request_client(client);
        }
    }
    if !plugin_clients.is_empty() {
        let auth_path = runtime_auth_path(config);
        let current: Arc<worker_runtime::plugin::remote::CurrentPluginServer> =
            Arc::new(move |workspace| {
                read_runtime_auth_file(&auth_path)
                    .ok()
                    .and_then(|auth| {
                        auth.workspace_issuers
                            .into_iter()
                            .find(|issuer| issuer.workspace_id == workspace)
                    })
                    .ok_or(yoi_plugin_runtime::delivery::DeliveryError::Denied)
            });
        let providers = Arc::new(
            worker_runtime::plugin::remote::RemotePluginRuntimeProviders::new(
                plugin_clients,
                current,
            ),
        );
        let plugins = worker_runtime::plugin::PinnedPluginToolRuntime::new(
            providers,
            &runtime_store_dir.with_extension("plugin-cache"),
        )
        .map_err(ProcessError::WorkerAdapter)?;
        factory = factory.with_plugin_runtime(Arc::new(plugins));
    }
    let mut backend_resource_client: Option<
        Arc<dyn worker_runtime::resource::BackendResourceClient>,
    > = None;
    if let Some(endpoint) = config.backend_resource_endpoint.clone() {
        let identity = runtime_auth.identity.as_ref().ok_or_else(|| {
            ProcessError::auth(
                "--backend-resource-endpoint requires a configured Runtime identity".to_owned(),
            )
        })?;
        let [workspace_issuer] = runtime_auth.workspace_issuers.as_slice() else {
            return Err(ProcessError::auth(
                "--backend-resource-endpoint requires exactly one trusted Workspace issuer"
                    .to_owned(),
            ));
        };
        let client = Arc::new(
            worker_runtime::resource::HttpBackendResourceClient::new(
                endpoint,
                config.backend_resource_token.clone(),
            )
            .with_workspace_request_client(
                RuntimeWorkspaceRequestClient::new(
                    workspace_issuer.workspace_id.clone(),
                    workspace_issuer.backend_url.clone(),
                    identity.identity_id.clone(),
                )
                .with_runtime_request_source(identity, workspace_issuer.backend_url.clone()),
            ),
        );
        factory = factory.with_resource_client(client.clone());
        backend_resource_client = Some(client);
    }
    let mut workspace_backend_resource_clients: Vec<(
        String,
        Arc<dyn worker_runtime::resource::BackendResourceClient>,
    )> = Vec::new();
    if config.backend_resource_endpoint.is_none()
        && let Some(identity) = runtime_auth.identity.as_ref()
    {
        for workspace_issuer in runtime_auth
            .workspace_issuers
            .iter()
            .filter(|issuer| issuer.state == WorkspaceIssuerTrustState::Active)
        {
            let endpoint = workspace_backend_resource_endpoint(
                &workspace_issuer.backend_url,
                &workspace_issuer.workspace_id,
            );
            let client = Arc::new(
                worker_runtime::resource::HttpBackendResourceClient::new(
                    endpoint,
                    config.backend_resource_token.clone(),
                )
                .with_workspace_request_client(
                    RuntimeWorkspaceRequestClient::new(
                        workspace_issuer.workspace_id.clone(),
                        workspace_issuer.backend_url.clone(),
                        identity.identity_id.clone(),
                    )
                    .with_runtime_request_source(identity, workspace_issuer.backend_url.clone()),
                ),
            );
            workspace_backend_resource_clients
                .push((workspace_issuer.workspace_id.clone(), client));
        }
    }
    let backend = Arc::new(
        WorkerRuntimeExecutionBackend::new(factory)
            .map_err(ProcessError::WorkerAdapter)?
            .with_working_directory_materializer(
                RuntimeGitMaterializer::new(fs_paths.workdir_target.clone())
                    .with_command_host(command_host),
            ),
    );

    let runtime = match &config.http.store {
        RuntimeHttpStoreSelection::Memory => {
            Runtime::with_execution_backend(runtime_options_from_http(&config.http), backend)
                .map_err(ProcessError::Runtime)?
        }
        RuntimeHttpStoreSelection::Fs { root } => {
            let mut options = FsRuntimeStoreOptions::new(root.clone()).with_runtime_id(
                runtime_auth
                    .identity
                    .as_ref()
                    .map(|identity| identity.identity_id.as_str())
                    .unwrap_or("local"),
            );
            options.display_name = config.http.display_name.clone();
            Runtime::with_fs_store_and_execution_backend(options, backend)
                .map_err(ProcessError::Runtime)?
        }
        _ => {
            return Err(ProcessError::usage(
                "unsupported Runtime catalog store selection".to_string(),
            ));
        }
    };
    if let Some(identity) = runtime_auth.identity.as_ref() {
        runtime
            .bind_runtime_identity(&identity.identity_id)
            .map_err(ProcessError::Runtime)?;
    }
    if let Some(client) = backend_resource_client {
        runtime
            .install_backend_resource_client(client)
            .map_err(ProcessError::Runtime)?;
    }
    for (workspace_id, client) in workspace_backend_resource_clients {
        runtime
            .install_workspace_backend_resource_client(workspace_id, client)
            .map_err(ProcessError::Runtime)?;
    }
    Ok(runtime)
}

fn workspace_backend_resource_endpoint(backend_url: &str, workspace_id: &str) -> String {
    format!(
        "{}/api/runtime/v1/workspaces/{workspace_id}/resources/fetch",
        backend_url.trim_end_matches('/'),
    )
}

fn runtime_options_from_http(config: &RuntimeHttpServerConfig) -> RuntimeOptions {
    RuntimeOptions {
        display_name: config.display_name.clone(),
    }
}

fn default_fs_root() -> PathBuf {
    manifest::paths::data_dir().unwrap_or_else(|| env::temp_dir().join("yoi"))
}

fn parse_args<I, S>(args: I) -> Result<Option<ProcessConfig>, ProcessError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut config = ProcessConfig::default()?;
    let mut args = args.into_iter().map(Into::into).collect::<VecDeque<_>>();

    while let Some(arg) = args.pop_front() {
        let (flag, inline_value) = split_flag_value(arg)?;
        match flag.as_str() {
            "--help" | "-h" => return Ok(None),
            #[cfg(feature = "restore-checkpoints")]
            "--test-restore-checkpoint" => {
                let path = take_value(&flag, inline_value, &mut args)?;
                if config.test_restore_checkpoint.is_some() {
                    return Err(ProcessError::usage(
                        "--test-restore-checkpoint may only be specified once".into(),
                    ));
                }
                config.test_restore_checkpoint = Some(
                    worker_runtime::restore_checkpoints::RestoreCheckpointConfig::from_path(
                        Path::new(&path),
                    )
                    .map_err(ProcessError::Runtime)?,
                );
            }
            "--config" => {
                let value = take_value(&flag, inline_value, &mut args)?;
                if value.is_empty() || config.host_config_path.is_some() {
                    return Err(ProcessError::usage(
                        "--config requires one nonempty path".into(),
                    ));
                }
                config.host_config_path = Some(PathBuf::from(value));
            }
            "--bind" => {
                let value = take_value(&flag, inline_value, &mut args)?;
                config.http.bind_addr = value.parse::<SocketAddr>().map_err(|error| {
                    ProcessError::usage(format!("invalid --bind socket address `{value}`: {error}"))
                })?;
            }
            "--display-name" => {
                config.http.display_name = Some(take_value(&flag, inline_value, &mut args)?);
            }
            "--fs-worker-dir" => {
                config.fs_worker_dir =
                    Some(PathBuf::from(take_value(&flag, inline_value, &mut args)?));
            }
            "--fs-runtime-dir" => {
                config.fs_runtime_dir =
                    Some(PathBuf::from(take_value(&flag, inline_value, &mut args)?));
            }
            "--workdir-target" => {
                config.workdir_target =
                    Some(PathBuf::from(take_value(&flag, inline_value, &mut args)?));
            }
            "--backend-resource-endpoint" => {
                config.backend_resource_endpoint =
                    Some(take_value(&flag, inline_value, &mut args)?);
            }
            "--backend-resource-token" => {
                config.backend_resource_token = Some(take_value(&flag, inline_value, &mut args)?);
            }
            "--store" => {
                let value = take_value(&flag, inline_value, &mut args)?;
                if !matches!(value.as_str(), "fs" | "fs-store") {
                    return Err(ProcessError::usage(format!(
                        "unsupported --store `{value}`; only `fs` is accepted (use --no-store for ephemeral mode)"
                    )));
                }
            }
            "--no-store" => {
                ensure_no_inline_value(&flag, inline_value.as_deref())?;
                config.no_store = true;
            }
            "--fs-root" => {
                let value = take_value(&flag, inline_value, &mut args)?;
                config.fs_root = Some(PathBuf::from(value));
            }
            "--local-token" => {
                let value = take_value(&flag, inline_value, &mut args)?;
                if value.is_empty() {
                    return Err(ProcessError::usage(
                        "--local-token must not be empty when provided".to_string(),
                    ));
                }
                config.http.local_token = Some(value);
            }
            "--local-token-env" => {
                let name = take_value(&flag, inline_value, &mut args)?;
                let value = env::var(&name).map_err(|error| {
                    ProcessError::usage(format!(
                        "failed to read --local-token-env `{name}`: {error}"
                    ))
                })?;
                if value.is_empty() {
                    return Err(ProcessError::usage(format!(
                        "--local-token-env `{name}` resolved to an empty value"
                    )));
                }
                config.http.local_token = Some(value);
            }
            _ => {
                return Err(ProcessError::usage(format!("unknown argument `{flag}`")));
            }
        }
    }

    apply_store_selection(&mut config);
    #[cfg(feature = "restore-checkpoints")]
    if config.test_restore_checkpoint.is_some() && config.no_store {
        return Err(ProcessError::usage(
            "--test-restore-checkpoint requires an fs Runtime store".into(),
        ));
    }
    Ok(Some(config))
}

fn split_flag_value(arg: String) -> Result<(String, Option<String>), ProcessError> {
    if !arg.starts_with('-') {
        return Err(ProcessError::usage(format!(
            "unexpected positional argument `{arg}`"
        )));
    }
    if let Some((flag, value)) = arg.split_once('=') {
        Ok((flag.to_string(), Some(value.to_string())))
    } else {
        Ok((arg, None))
    }
}

fn take_value(
    flag: &str,
    inline_value: Option<String>,
    args: &mut VecDeque<String>,
) -> Result<String, ProcessError> {
    if let Some(value) = inline_value {
        return Ok(value);
    }
    args.pop_front()
        .ok_or_else(|| ProcessError::usage(format!("{flag} requires a value")))
}

fn ensure_no_inline_value(flag: &str, inline_value: Option<&str>) -> Result<(), ProcessError> {
    if inline_value.is_some() {
        return Err(ProcessError::usage(format!(
            "{flag} does not accept a value"
        )));
    }
    Ok(())
}

fn apply_store_selection(config: &mut ProcessConfig) {
    if config.no_store {
        config.http.store = RuntimeHttpStoreSelection::Memory;
    } else {
        let runtime_dir = config.resolved_fs_paths().runtime_dir;
        config.http.store = RuntimeHttpStoreSelection::Fs { root: runtime_dir };
    }
}

const RUNTIME_CONFIG_TEMPLATE: &str = "\
[workdir.command]
isolation = \"systemd\"
# Optional per-command bytes approved for this Runtime host (at least 16 MiB).
# Omit memory_max for systemd isolation without an explicit memory cap.
# No memory budget is inferred from the host.
# memory_max = <host-approved byte count>
";

// This is Runtime process input, not a Server, Workspace or Worker setting.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RuntimeProcessConfigFile {
    workdir: manifest::host_config::WorkdirHostConfig,
}

impl RuntimeProcessConfigFile {
    fn path_for_config_dir(dir: impl AsRef<Path>) -> PathBuf {
        dir.as_ref().join("runtime.toml")
    }

    fn default_path() -> Option<PathBuf> {
        manifest::paths::config_dir().map(Self::path_for_config_dir)
    }

    fn load(explicit_path: Option<&Path>) -> Result<Self, String> {
        let path = explicit_path
            .map(Path::to_path_buf)
            .or_else(Self::default_path);
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let config = match manifest::host_config::read_host_config::<Self>(&path)? {
            Some(config) => config,
            None if explicit_path.is_none() => Self::default(),
            None => {
                return Err(format!(
                    "Runtime config `{}` does not exist; create it with `worker-runtime init-config --config <PATH>`",
                    path.display()
                ));
            }
        };
        config
            .workdir
            .command
            .validate()
            .map_err(|error| format!("invalid Runtime config `{}`: {error}", path.display()))?;
        Ok(config)
    }

    fn create_template(path: &Path) -> Result<(), String> {
        use std::io::Write as _;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|_| "cannot create Runtime config directory".to_string())?;
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|_| {
                format!(
                    "cannot create Runtime config `{}`; existing files are never overwritten",
                    path.display()
                )
            })?;
        file.write_all(RUNTIME_CONFIG_TEMPLATE.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|_| "cannot write Runtime config template".to_string())
    }
}

fn run_init_config_command(args: &[String]) -> Result<(), ProcessError> {
    if args == ["--help"] || args == ["-h"] {
        println!(
            "worker-runtime init-config [--config <PATH>]\nCreates runtime.toml without overwriting existing files. With systemd isolation, [workdir.command] memory_max is optional (unset: no explicit memory cap)."
        );
        return Ok(());
    }
    let path = match args {
        [] => RuntimeProcessConfigFile::default_path().ok_or_else(|| {
            ProcessError::usage("Runtime config directory unavailable; use --config <PATH>".into())
        })?,
        [flag, path] if flag == "--config" && !path.is_empty() && !path.starts_with('-') => {
            PathBuf::from(path)
        }
        [flag]
            if flag
                .strip_prefix("--config=")
                .is_some_and(|p| !p.is_empty()) =>
        {
            PathBuf::from(&flag[9..])
        }
        _ => {
            return Err(ProcessError::usage(
                "expected init-config [--config <PATH>]".into(),
            ));
        }
    };
    RuntimeProcessConfigFile::create_template(&path).map_err(ProcessError::WorkerAdapter)?;
    println!("Created Runtime config {}", path.display());
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProcessConfig {
    host_config_path: Option<PathBuf>,
    http: RuntimeHttpServerConfig,
    fs_root: Option<PathBuf>,
    fs_worker_dir: Option<PathBuf>,
    fs_runtime_dir: Option<PathBuf>,
    workdir_target: Option<PathBuf>,
    no_store: bool,
    backend_resource_endpoint: Option<String>,
    backend_resource_token: Option<String>,
    #[cfg(feature = "restore-checkpoints")]
    test_restore_checkpoint: Option<worker_runtime::restore_checkpoints::RestoreCheckpointConfig>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FsPathConfig {
    root: PathBuf,
    worker_dir: PathBuf,
    runtime_dir: PathBuf,
    workdir_target: PathBuf,
}

impl ProcessConfig {
    fn default() -> Result<Self, ProcessError> {
        Ok(Self {
            host_config_path: None,
            http: RuntimeHttpServerConfig::default(),
            fs_root: None,
            fs_worker_dir: None,
            fs_runtime_dir: None,
            workdir_target: None,
            no_store: false,
            backend_resource_endpoint: None,
            backend_resource_token: None,
            #[cfg(feature = "restore-checkpoints")]
            test_restore_checkpoint: None,
        })
    }

    fn resolved_fs_paths(&self) -> FsPathConfig {
        let root = self.fs_root.clone().unwrap_or_else(default_fs_root);
        FsPathConfig {
            worker_dir: self
                .fs_worker_dir
                .clone()
                .unwrap_or_else(|| root.join("worker")),
            runtime_dir: self
                .fs_runtime_dir
                .clone()
                .unwrap_or_else(|| root.join("runtime")),
            workdir_target: self
                .workdir_target
                .clone()
                .unwrap_or_else(|| root.join("workdirs")),
            root,
        }
    }
}

#[derive(Debug)]
enum ProcessError {
    Usage(String),
    Server(RuntimeHttpServerError),
    Runtime(RuntimeError),
    WorkerAdapter(String),
    Auth(String),
    Io(std::io::Error),
}

impl ProcessError {
    fn usage(message: String) -> Self {
        Self::Usage(message)
    }

    fn auth(message: impl Into<String>) -> Self {
        Self::Auth(message.into())
    }
}

impl fmt::Display for ProcessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) => message.fmt(f),
            Self::Server(error) => error.fmt(f),
            Self::Runtime(error) => error.fmt(f),
            Self::WorkerAdapter(error) => error.fmt(f),
            Self::Auth(error) => error.fmt(f),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl Error for ProcessError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Usage(_) | Self::WorkerAdapter(_) | Self::Auth(_) => None,
            Self::Server(error) => Some(error),
            Self::Runtime(error) => Some(error),
            Self::Io(error) => Some(error),
        }
    }
}

impl From<RuntimeHttpServerError> for ProcessError {
    fn from(error: RuntimeHttpServerError) -> Self {
        Self::Server(error)
    }
}

impl From<std::io::Error> for ProcessError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

const MAX_RUNTIME_AUTH_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_WORKSPACE_IDENTITY_BUNDLE_BYTES: u64 = 64 * 1024;
const DEFAULT_TRUST_WORKSPACE_LIST_LIMIT: usize = 100;
const MAX_TRUST_WORKSPACE_LIST_LIMIT: usize = 100;

#[derive(Serialize)]
struct WorkspaceIssuerTrustListPage {
    offset: usize,
    limit: usize,
    total: usize,
    records: Vec<WorkspaceIssuerTrustRecord>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct RuntimeAuthFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<RuntimeIdentityMaterial>,
    #[serde(default)]
    workspace_issuers: Vec<WorkspaceIssuerTrustRecord>,
    /// Frozen pre-ID issuer records, retained as TOML history only, never as authority.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    archived_legacy_issuers: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct RuntimePublicIdentityView {
    identity_id: String,
    public_key: String,
}

fn runtime_public_identity_view(identity: &RuntimeIdentityMaterial) -> RuntimePublicIdentityView {
    RuntimePublicIdentityView {
        identity_id: identity.identity_id.clone(),
        public_key: identity.public_key.clone(),
    }
}

fn run_trust_workspace_command(mut args: VecDeque<String>) -> Result<(), ProcessError> {
    let subcommand = args.pop_front().ok_or_else(|| {
        ProcessError::usage(
            "trust-workspace requires add, list, show, replace, or revoke".to_string(),
        )
    })?;
    match subcommand.as_str() {
        "add" | "replace" => {
            let bundle_path = take_required_auth_option(&mut args, "--bundle")?;
            let config = parse_trust_workspace_storage_flags(&mut args)?;
            let auth_path = runtime_auth_path(&config);
            let mut auth = read_runtime_auth_file(&auth_path)?;
            let bundle_bytes = read_workspace_identity_bundle(Path::new(&bundle_path))?;
            let bundle = serde_json::from_slice(&bundle_bytes).map_err(|_| {
                ProcessError::auth("Workspace signing public identity bundle is invalid")
            })?;
            let now_unix = unix_now_i64()?;
            let (mutation, record) = if subcommand == "add" {
                add_workspace_issuer_trust(&mut auth.workspace_issuers, bundle, now_unix)
            } else {
                replace_workspace_issuer_trust(&mut auth.workspace_issuers, bundle, now_unix)
            }
            .map_err(workspace_trust_process_error)?;
            if mutation != WorkspaceIssuerTrustMutation::Unchanged {
                write_runtime_auth_file(&auth_path, &auth)?;
            }
            print_workspace_trust_mutation(mutation, &record);
            Ok(())
        }
        "list" => {
            let (config, offset, limit) = parse_trust_workspace_list_flags(&mut args)?;
            let auth_path = runtime_auth_path(&config);
            let mut records = read_runtime_auth_file(&auth_path)?.workspace_issuers;
            records.sort_by(|left, right| left.workspace_id.cmp(&right.workspace_id));
            let total = records.len();
            let records = records.into_iter().skip(offset).take(limit).collect();
            let output = serde_json::to_string_pretty(&WorkspaceIssuerTrustListPage {
                offset,
                limit,
                total,
                records,
            })
            .map_err(|_| ProcessError::auth("Workspace issuer trust output failed"))?;
            println!("{output}");
            Ok(())
        }
        "show" => {
            let workspace_id = take_required_auth_option(&mut args, "--workspace-id")?;
            let config = parse_trust_workspace_storage_flags(&mut args)?;
            let auth_path = runtime_auth_path(&config);
            let auth = read_runtime_auth_file(&auth_path)?;
            let record = auth
                .workspace_issuers
                .iter()
                .find(|record| record.workspace_id == workspace_id)
                .ok_or_else(|| ProcessError::auth("Workspace issuer trust is not registered"))?;
            let output = serde_json::to_string_pretty(record)
                .map_err(|_| ProcessError::auth("Workspace issuer trust output failed"))?;
            println!("{output}");
            Ok(())
        }
        "revoke" => {
            let workspace_id = take_required_auth_option(&mut args, "--workspace-id")?;
            let config = parse_trust_workspace_storage_flags(&mut args)?;
            let auth_path = runtime_auth_path(&config);
            let mut auth = read_runtime_auth_file(&auth_path)?;
            let (mutation, record) = revoke_workspace_issuer_trust(
                &mut auth.workspace_issuers,
                &workspace_id,
                unix_now_i64()?,
            )
            .map_err(workspace_trust_process_error)?;
            if mutation != WorkspaceIssuerTrustMutation::Unchanged {
                write_runtime_auth_file(&auth_path, &auth)?;
            }
            print_workspace_trust_mutation(mutation, &record);
            Ok(())
        }
        _ => Err(ProcessError::usage(
            "unknown trust-workspace command".to_string(),
        )),
    }
}

fn parse_trust_workspace_storage_flags(
    args: &mut VecDeque<String>,
) -> Result<ProcessConfig, ProcessError> {
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        if matches!(argument.as_str(), "--fs-root" | "--fs-runtime-dir") {
            if index + 1 >= args.len() {
                return Err(ProcessError::usage(
                    "invalid trust-workspace storage arguments".to_string(),
                ));
            }
            index += 2;
            continue;
        }
        if argument
            .strip_prefix("--fs-root=")
            .or_else(|| argument.strip_prefix("--fs-runtime-dir="))
            .is_some_and(|value| !value.is_empty())
        {
            index += 1;
            continue;
        }
        return Err(ProcessError::usage(
            "invalid trust-workspace storage arguments".to_string(),
        ));
    }
    parse_auth_storage_flags(args)
        .map_err(|_| ProcessError::usage("invalid trust-workspace storage arguments".to_string()))
}

fn parse_trust_workspace_list_flags(
    args: &mut VecDeque<String>,
) -> Result<(ProcessConfig, usize, usize), ProcessError> {
    let mut storage = VecDeque::new();
    let mut offset = None;
    let mut limit = None;
    while let Some(argument) = args.pop_front() {
        if matches!(argument.as_str(), "--fs-root" | "--fs-runtime-dir") {
            let value = args.pop_front().ok_or_else(|| {
                ProcessError::usage("invalid trust-workspace list arguments".to_string())
            })?;
            storage.push_back(argument);
            storage.push_back(value);
            continue;
        }
        if argument.starts_with("--fs-root=") || argument.starts_with("--fs-runtime-dir=") {
            if argument.ends_with('=') {
                return Err(ProcessError::usage(
                    "invalid trust-workspace list arguments".to_string(),
                ));
            }
            storage.push_back(argument);
            continue;
        }
        let (name, inline_value) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(name, value)| {
                (name, Some(value))
            });
        if !matches!(name, "--offset" | "--limit") {
            return Err(ProcessError::usage(
                "invalid trust-workspace list arguments".to_string(),
            ));
        }
        let value = match inline_value {
            Some(value) if !value.is_empty() => value.to_string(),
            Some(_) => {
                return Err(ProcessError::usage(
                    "invalid trust-workspace list arguments".to_string(),
                ));
            }
            None => args.pop_front().ok_or_else(|| {
                ProcessError::usage("invalid trust-workspace list arguments".to_string())
            })?,
        };
        let parsed = value.parse::<usize>().map_err(|_| {
            ProcessError::usage("invalid trust-workspace list arguments".to_string())
        })?;
        match name {
            "--offset" if offset.replace(parsed).is_none() => {}
            "--limit"
                if (1..=MAX_TRUST_WORKSPACE_LIST_LIMIT).contains(&parsed)
                    && limit.replace(parsed).is_none() => {}
            _ => {
                return Err(ProcessError::usage(
                    "invalid trust-workspace list arguments".to_string(),
                ));
            }
        }
    }
    let config = parse_trust_workspace_storage_flags(&mut storage)?;
    let offset = offset.unwrap_or(0);
    if offset > MAX_WORKSPACE_ISSUER_TRUST_RECORDS {
        return Err(ProcessError::usage(
            "invalid trust-workspace list arguments".to_string(),
        ));
    }
    Ok((
        config,
        offset,
        limit.unwrap_or(DEFAULT_TRUST_WORKSPACE_LIST_LIMIT),
    ))
}

fn workspace_trust_process_error(_: WorkspaceIssuerTrustError) -> ProcessError {
    ProcessError::auth("Workspace issuer trust mutation was rejected")
}

fn read_workspace_identity_bundle(path: &Path) -> Result<Vec<u8>, ProcessError> {
    use std::io::Read as _;

    let file = std::fs::File::open(path).map_err(|_| {
        ProcessError::auth("Workspace signing public identity bundle is unavailable")
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_WORKSPACE_IDENTITY_BUNDLE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| {
            ProcessError::auth("Workspace signing public identity bundle is unavailable")
        })?;
    if bytes.len() as u64 > MAX_WORKSPACE_IDENTITY_BUNDLE_BYTES {
        return Err(ProcessError::auth(
            "Workspace signing public identity bundle is too large",
        ));
    }
    Ok(bytes)
}

fn take_required_auth_option(
    args: &mut VecDeque<String>,
    expected: &str,
) -> Result<String, ProcessError> {
    let argument = args
        .pop_front()
        .ok_or_else(|| ProcessError::usage(format!("missing required `{expected}`")))?;
    let (flag, inline_value) = split_flag_value(argument)
        .map_err(|_| ProcessError::usage("invalid trust-workspace argument".to_string()))?;
    if flag != expected {
        return Err(ProcessError::usage(
            "invalid trust-workspace argument".to_string(),
        ));
    }
    take_value(&flag, inline_value, args)
        .map_err(|_| ProcessError::usage("invalid trust-workspace argument".to_string()))
}

fn unix_now_i64() -> Result<i64, ProcessError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| ProcessError::auth("system clock is before the Unix epoch"))?
        .as_secs();
    i64::try_from(now).map_err(|_| ProcessError::auth("system clock is out of range"))
}

fn print_workspace_trust_mutation(
    mutation: WorkspaceIssuerTrustMutation,
    record: &WorkspaceIssuerTrustRecord,
) {
    let action = match mutation {
        WorkspaceIssuerTrustMutation::Added => "added",
        WorkspaceIssuerTrustMutation::Replaced => "replaced",
        WorkspaceIssuerTrustMutation::Revoked => "revoked",
        WorkspaceIssuerTrustMutation::Unchanged => "unchanged",
    };
    println!(
        "Workspace issuer trust {action}: workspace={} key={} fingerprint={} trust_id={} state={:?}",
        record.workspace_id,
        record.key_id,
        record.public_key_fingerprint,
        record.trust_id,
        record.state,
    );
}

fn runtime_auth_path(config: &ProcessConfig) -> PathBuf {
    config.resolved_fs_paths().runtime_dir.join("auth.toml")
}

fn read_runtime_auth_file(path: &Path) -> Result<RuntimeAuthFile, ProcessError> {
    if !path.exists() {
        return Ok(RuntimeAuthFile::default());
    }
    use std::io::Read as _;

    let file = std::fs::File::open(path)
        .map_err(|_| ProcessError::auth("runtime auth store is unavailable"))?;
    let mut contents = Vec::new();
    file.take(MAX_RUNTIME_AUTH_FILE_BYTES + 1)
        .read_to_end(&mut contents)
        .map_err(|_| ProcessError::auth("runtime auth store is unavailable"))?;
    if contents.len() as u64 > MAX_RUNTIME_AUTH_FILE_BYTES {
        return Err(ProcessError::auth("runtime auth store is too large"));
    }
    let contents = String::from_utf8(contents)
        .map_err(|_| ProcessError::auth("runtime auth store is corrupt"))?;
    let mut document: toml::Value = toml::from_str(&contents)
        .map_err(|_| ProcessError::auth("runtime auth store is corrupt"))?;
    let mut migrated = false;
    let mut archived_legacy_issuers = Vec::new();
    if let Some(records) = document
        .get_mut("workspace_issuers")
        .and_then(toml::Value::as_array_mut)
    {
        for value in records {
            if value.get("identity_revision").is_some() || value.get("trust_generation").is_some() {
                let legacy = serde_json::to_value(&*value)
                    .map_err(|_| ProcessError::auth("runtime auth store is corrupt"))?;
                let record =
                    worker_runtime::workspace_issuer::migrate_legacy_workspace_issuer_trust_record(
                        legacy,
                    )
                    .map_err(|_| ProcessError::auth("runtime legacy trust store is corrupt"))?;
                archived_legacy_issuers.push(toml::to_string(&*value).map_err(|_| {
                    ProcessError::auth("runtime auth history serialization failed")
                })?);
                *value = toml::Value::try_from(record).map_err(|_| {
                    ProcessError::auth("runtime auth migration serialization failed")
                })?;
                migrated = true;
            }
        }
    }
    let mut auth: RuntimeAuthFile = document
        .try_into()
        .map_err(|_| ProcessError::auth("runtime auth store is corrupt"))?;
    auth.archived_legacy_issuers.extend(archived_legacy_issuers);
    validate_workspace_issuer_trust_records(&auth.workspace_issuers)
        .map_err(|_| ProcessError::auth("runtime Workspace issuer trust store is corrupt"))?;
    if migrated {
        // Persist the validated migration without changing saved trust permissions.
        write_runtime_auth_file(path, &auth)?;
    }
    Ok(auth)
}

fn write_runtime_auth_file(path: &Path, auth: &RuntimeAuthFile) -> Result<(), ProcessError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let contents = toml::to_string_pretty(auth)
        .map_err(|_| ProcessError::auth("runtime auth store serialization failed"))?;
    if contents.len() as u64 > MAX_RUNTIME_AUTH_FILE_BYTES {
        return Err(ProcessError::auth("runtime auth store is too large"));
    }
    write_secret_file(path, contents.as_bytes())
}

fn write_secret_file(path: &Path, contents: &[u8]) -> Result<(), ProcessError> {
    use std::io::Write as _;

    let parent = path
        .parent()
        .ok_or_else(|| ProcessError::auth("runtime auth store path has no parent"))?;
    let temporary_path = parent.join(format!(".runtime-auth-{}.tmp", uuid::Uuid::now_v7()));
    let write_result = (|| -> Result<(), ProcessError> {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary_path)?;
        file.write_all(contents)?;
        file.sync_all()?;
        std::fs::rename(&temporary_path, path)?;
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&temporary_path);
    }
    write_result
}

fn load_workspace_runtime_http_auth(
    config: &ProcessConfig,
) -> Result<Option<WorkspaceRuntimeHttpAuth>, ProcessError> {
    let auth = read_runtime_auth_file(&runtime_auth_path(config))?;
    let Some(identity) = auth.identity else {
        return Ok(None);
    };
    let replay_path = runtime_auth_path(config).with_extension("workspace-replay.json");
    let verifier = WorkspaceCapabilityVerifier::new(
        auth.workspace_issuers,
        Arc::new(FileWorkspaceClaimReplayProtection::new(replay_path)),
    )
    .map_err(|error| ProcessError::auth(format!("invalid Workspace issuer trust: {error}")))?;
    Ok(Some(WorkspaceRuntimeHttpAuth {
        verifier,
        runtime_id: identity.identity_id,
    }))
}

fn parse_auth_storage_flags(args: &mut VecDeque<String>) -> Result<ProcessConfig, ProcessError> {
    let mut config = ProcessConfig::default()?;
    while let Some(arg) = args.pop_front() {
        let (flag, inline_value) = split_flag_value(arg)?;
        match flag.as_str() {
            "--fs-root" => {
                config.fs_root = Some(PathBuf::from(take_value(&flag, inline_value, args)?));
            }
            "--fs-runtime-dir" => {
                config.fs_runtime_dir = Some(PathBuf::from(take_value(&flag, inline_value, args)?));
            }
            _ => {
                return Err(ProcessError::usage(format!(
                    "unknown auth command argument `{flag}`"
                )));
            }
        }
    }
    Ok(config)
}

fn run_auth_command(args: Vec<String>) -> Result<(), ProcessError> {
    let _guard = connect::lock_auth_commands(&args)?;
    let mut args = VecDeque::from(args);
    let command = args.pop_front().unwrap_or_default();
    match command.as_str() {
        "identity" => run_identity_command(args),
        "trust-workspace" => run_trust_workspace_command(args),
        "connect" => connect::run(args),
        _ => Err(ProcessError::usage(format!(
            "unknown auth command `{command}`"
        ))),
    }
}

fn run_identity_command(mut args: VecDeque<String>) -> Result<(), ProcessError> {
    let subcommand = args.pop_front().ok_or_else(|| {
        ProcessError::usage("identity requires subcommand `init` or `show`".to_string())
    })?;
    match subcommand.as_str() {
        "init" => {
            let mut runtime_id = None;
            let mut replace = false;
            let mut rest = VecDeque::new();
            while let Some(arg) = args.pop_front() {
                let (flag, inline_value) = split_flag_value(arg)?;
                match flag.as_str() {
                    "--runtime-id" => {
                        runtime_id = Some(take_value(&flag, inline_value, &mut args)?)
                    }
                    "--replace" => {
                        ensure_no_inline_value(&flag, inline_value.as_deref())?;
                        replace = true;
                    }
                    "--fs-root" | "--fs-runtime-dir" => {
                        rest.push_back(flag);
                        if let Some(value) = inline_value {
                            rest.push_back(value);
                        } else {
                            rest.push_back(args.pop_front().ok_or_else(|| {
                                ProcessError::usage(format!(
                                    "{} requires a value",
                                    rest.back().unwrap()
                                ))
                            })?);
                        }
                    }
                    _ => {
                        return Err(ProcessError::usage(format!(
                            "unknown identity init argument `{flag}`"
                        )));
                    }
                }
            }
            let config = parse_auth_storage_flags(&mut rest)?;
            let path = runtime_auth_path(&config);
            let mut auth = read_runtime_auth_file(&path)?;
            if auth.identity.is_some() && !replace {
                return Err(ProcessError::usage(format!(
                    "runtime identity already exists at {}; pass --replace to rotate it",
                    path.display()
                )));
            }
            let runtime_id = runtime_id.ok_or_else(|| {
                ProcessError::usage("identity init requires --runtime-id".to_string())
            })?;
            auth.identity = Some(
                RuntimeIdentityMaterial::generate(runtime_id)
                    .map_err(|error| ProcessError::auth(error.to_string()))?,
            );
            write_runtime_auth_file(&path, &auth)?;
            let identity = auth.identity.as_ref().unwrap();
            println!("runtime_id={}", identity.identity_id);
            println!("public_key={}", identity.public_key);
            println!("auth_file={}", path.display());
            Ok(())
        }
        "show" => {
            let mut json = false;
            let mut rest = VecDeque::new();
            while let Some(arg) = args.pop_front() {
                let (flag, inline_value) = split_flag_value(arg)?;
                match flag.as_str() {
                    "--json" => {
                        ensure_no_inline_value(&flag, inline_value.as_deref())?;
                        json = true;
                    }
                    "--fs-root" | "--fs-runtime-dir" => {
                        rest.push_back(flag);
                        if let Some(value) = inline_value {
                            rest.push_back(value);
                        } else {
                            rest.push_back(args.pop_front().ok_or_else(|| {
                                ProcessError::usage(format!(
                                    "{} requires a value",
                                    rest.back().unwrap()
                                ))
                            })?);
                        }
                    }
                    _ => {
                        return Err(ProcessError::usage(format!(
                            "unknown identity show argument `{flag}`"
                        )));
                    }
                }
            }
            let config = parse_auth_storage_flags(&mut rest)?;
            let path = runtime_auth_path(&config);
            let auth = read_runtime_auth_file(&path)?;
            let Some(identity) = auth.identity else {
                return Err(ProcessError::usage(format!(
                    "runtime identity is not initialized at {}",
                    path.display()
                )));
            };
            let view = runtime_public_identity_view(&identity);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&view)
                        .map_err(|error| ProcessError::auth(error.to_string()))?
                );
            } else {
                println!("runtime_id={}", view.identity_id);
                println!("public_key={}", view.public_key);
                println!("auth_file={}", path.display());
            }
            Ok(())
        }
        _ => Err(ProcessError::usage(format!(
            "unknown identity subcommand `{subcommand}`"
        ))),
    }
}

fn usage() -> &'static str {
    r#"Usage: yoi-runtime [OPTIONS]
       yoi-runtime init-config [--config <PATH>]
       yoi-runtime migrate --dry-run [--runtime-id <ID>] [OPTIONS]

Starts a worker-backed Runtime REST command API for a trusted backend/proxy.
Browsers must not connect to this Runtime service directly.

Options:
  --bind <ADDR>                         Bind socket address (default: 127.0.0.1:38800)
  --display-name <NAME>                 Runtime display name
  --fs-root <PATH>                      Filesystem-backed storage root (default: user data dir)
  --fs-worker-dir <PATH>                Worker storage directory (default: <fs-root>/worker)
  --fs-runtime-dir <PATH>               Runtime catalog directory (default: <fs-root>/runtime)
  --config <PATH>                      Runtime process runtime.toml (default: Yoi config directory); [workdir.command] controls execution protection
  --workdir-target <PATH>               Workdir materialization target (default: <fs-root>/workdirs)
  --backend-resource-endpoint <URL>     Internal Backend resource fetch endpoint for resource handles
  --backend-resource-token <TOKEN>      Optional bearer token for the Backend resource fetch endpoint
  --store <fs>                          Runtime catalog store kind (default: fs)
  --no-store                            Disable Runtime catalog persistence for ephemeral runs
  --local-token <TOKEN>                 Minimal local bearer token placeholder
  --local-token-env <ENV>               Read local bearer token placeholder from env
  -h, --help                            Show this help

Auth commands:
  identity init --runtime-id ID [--replace] [--fs-root PATH] [--fs-runtime-dir PATH]
  identity show [--json] [--fs-root PATH] [--fs-runtime-dir PATH]
  trust-workspace add --bundle PATH [--fs-root PATH] [--fs-runtime-dir PATH]
  trust-workspace list [--offset N] [--limit N] [--fs-root PATH] [--fs-runtime-dir PATH]
  trust-workspace show --workspace-id ID [--fs-root PATH] [--fs-runtime-dir PATH]
  trust-workspace replace --bundle PATH [--fs-root PATH] [--fs-runtime-dir PATH]
  trust-workspace revoke --workspace-id ID [--fs-root PATH] [--fs-runtime-dir PATH]
  connect request [--server-url URL] [--workspace-id ID] [--endpoint URL] [--display-name NAME]
                  [--fs-root PATH] [--fs-runtime-dir PATH]
  connect status --workspace-id ID [--server-url URL] [--fs-root PATH] [--fs-runtime-dir PATH]

Connect prompts for omitted Server URL, Workspace ID and reachable Runtime endpoint.
Compare the Workspace fingerprint through an independent trusted channel before confirming trust.
HTTPS authenticates the origin; first-contact TOFU is not authenticated Workspace key exchange.
Existing identity and trust are retained. Key changes/revocation require explicit manual resolution.
Approval, current binding and the connection test are separate observations, not request authority.
A running Runtime uses its startup trust snapshot; connect never restarts it."#
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn runtime_host_config_is_loaded_before_provider_construction() {
        let root = tempfile::tempdir().unwrap();
        let path = RuntimeProcessConfigFile::path_for_config_dir(root.path());
        std::fs::write(&path, "[workdir.command]\nisolation='unconfined'").unwrap();
        let config = parse_args(["--config", path.to_str().unwrap()])
            .unwrap()
            .unwrap();
        prepare_command_host(&config).await.unwrap();
        std::fs::write(&path, "[workdir.command]\nmemory_max=0").unwrap();
        let error = prepare_command_host(&config).await.unwrap_err().to_string();
        assert!(error.contains("workdir.command.memory_max"), "{error}");
        assert!(error.contains(path.to_str().unwrap()), "{error}");
        std::fs::remove_file(&path).unwrap();
        assert!(prepare_command_host(&config).await.is_err());
    }

    #[test]
    fn runtime_host_config_template_is_owned_by_runtime_and_never_overwrites() {
        let root = tempfile::tempdir().unwrap();
        let server = root.path().join("server.toml");
        let client = root.path().join("client.toml");
        std::fs::write(&server, "server-owned").unwrap();
        std::fs::write(&client, "client-owned").unwrap();
        let path = RuntimeProcessConfigFile::path_for_config_dir(root.path());
        let args = ["--config".into(), path.to_str().unwrap().into()];
        run_init_config_command(&args).unwrap();
        let original = std::fs::read(&path).unwrap();
        let config = RuntimeProcessConfigFile::load(Some(&path)).unwrap();
        assert_eq!(
            config.workdir.command.isolation,
            manifest::host_config::CommandIsolation::Systemd
        );
        assert!(config.workdir.command.memory_max.is_none());
        assert!(run_init_config_command(&args).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read_to_string(server).unwrap(), "server-owned");
        assert_eq!(std::fs::read_to_string(client).unwrap(), "client-owned");
        std::fs::write(&path, "[browser]\npublic_urls=['https://example.test']").unwrap();
        assert!(RuntimeProcessConfigFile::load(Some(&path)).is_err());
    }

    #[test]
    fn runtime_host_config_flag_rejects_empty_or_repeated_paths() {
        for args in [
            vec!["--config="],
            vec!["--config"],
            vec!["--config=a", "--config=b"],
        ] {
            assert!(parse_args(args).is_err());
        }
    }

    #[test]
    fn checkpoint_cli_is_absent_by_default() {
        let config = parse_args([] as [&str; 0]).unwrap().unwrap();
        #[cfg(feature = "restore-checkpoints")]
        assert!(config.test_restore_checkpoint.is_none());
        #[cfg(not(feature = "restore-checkpoints"))]
        {
            let _ = config;
            let error = parse_args(["--test-restore-checkpoint", "never-opened.json"]).unwrap_err();
            assert!(error.to_string().contains("unknown argument"));
        }
    }

    #[cfg(feature = "restore-checkpoints")]
    #[test]
    fn checkpoint_cli_requires_valid_explicit_file_and_fs_store() {
        use worker_runtime::restore_checkpoints::{
            RestoreCheckpointConfig, RestoreCheckpointStage,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("checkpoint.json");
        let checkpoint = RestoreCheckpointConfig {
            endpoint: "127.0.0.1:1234".parse().unwrap(),
            worker_id: protocol::WorkerId::now_v7(),
            stage: RestoreCheckpointStage::CommittedPreterminal,
            nonce: "cli-test".into(),
        };
        std::fs::write(&path, serde_json::to_vec(&checkpoint).unwrap()).unwrap();
        let args = ["--test-restore-checkpoint", path.to_str().unwrap()];
        let config = parse_args(args).unwrap().unwrap();
        assert_eq!(config.test_restore_checkpoint, Some(checkpoint));
        assert!(parse_args([args[0], args[1], "--no-store"]).is_err());
        assert!(parse_args([args[0], args[1], args[0], args[1]]).is_err());
        assert!(parse_args([args[0]]).is_err());
        std::fs::write(&path, b"private-invalid-body").unwrap();
        let error = parse_args(args).unwrap_err().to_string();
        assert!(!error.contains("private-invalid-body"));
        std::fs::remove_file(&path).unwrap();
        assert!(parse_args(args).is_err());
    }

    #[test]
    fn help_does_not_start_server() {
        assert!(parse_args(["--help"]).unwrap().is_none());
    }

    #[test]
    fn default_bind_addr_is_stable_for_local_dev() {
        let config = parse_args([] as [&str; 0]).unwrap().unwrap();

        assert_eq!(
            config.http.bind_addr,
            "127.0.0.1:38800".parse::<SocketAddr>().unwrap()
        );
    }

    #[test]
    fn rejects_removed_workspace_cwd_and_worker_path_options() {
        assert!(parse_args(["--workspace", "/tmp/workspace"]).is_err());
        assert!(parse_args(["--cwd", "/tmp/workspace"]).is_err());
        assert!(parse_args(["--worker-store-dir", "/tmp/sessions"]).is_err());
        assert!(parse_args(["--worker-metadata-dir", "/tmp/metadata"]).is_err());
        assert!(parse_args(["--worker-runtime-base-dir", "/tmp/runtime"]).is_err());
        assert!(parse_args(["--profile", "builtin:coder"]).is_err());
    }

    #[test]
    fn rejects_store_memory_in_favor_of_no_store() {
        assert!(parse_args(["--store", "memory"]).is_err());
    }

    #[test]
    fn parses_runtime_process_config() {
        let config = parse_args([
            "--bind",
            "127.0.0.1:0",
            "--display-name",
            "Runtime Alpha",
            "--local-token-env",
            "TEST_RUNTIME_TOKEN",
        ]);
        assert!(config.is_err());

        unsafe {
            env::set_var("TEST_RUNTIME_TOKEN", "secret-token");
        }
        let config = parse_args([
            "--bind",
            "127.0.0.1:0",
            "--display-name",
            "Runtime Alpha",
            "--local-token-env",
            "TEST_RUNTIME_TOKEN",
        ])
        .unwrap()
        .unwrap();
        unsafe {
            env::remove_var("TEST_RUNTIME_TOKEN");
        }

        assert_eq!(config.http.bind_addr, "127.0.0.1:0".parse().unwrap());
        assert_eq!(config.http.display_name.as_deref(), Some("Runtime Alpha"));
        assert_eq!(config.http.local_token.as_deref(), Some("secret-token"));
    }

    #[test]
    fn parses_fs_store_runtime_process_config() {
        let config = parse_args([
            "--store",
            "fs",
            "--fs-root",
            "/tmp/yoi",
            "--fs-worker-dir",
            "/tmp/yoi-worker",
            "--fs-runtime-dir",
            "/tmp/yoi-runtime",
            "--workdir-target",
            "/tmp/yoi-workdirs",
        ])
        .unwrap()
        .unwrap();
        assert!(matches!(
            config.http.store,
            RuntimeHttpStoreSelection::Fs { ref root } if root == &PathBuf::from("/tmp/yoi-runtime")
        ));
        let paths = config.resolved_fs_paths();
        assert_eq!(paths.worker_dir, PathBuf::from("/tmp/yoi-worker"));
        assert_eq!(paths.workdir_target, PathBuf::from("/tmp/yoi-workdirs"));
    }

    #[test]
    fn migration_dry_run_accepts_retained_schema_without_workers_field() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime");
        std::fs::create_dir_all(root.join("workers")).unwrap();
        std::fs::write(
            root.join("runtime.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "schema_version": 21,
                "display_name": "local",
                "backend": "fs_store",
                "status": "running",
                "next_diagnostic_id": 1,
                "config_bundles": {},
                "subject_delete_worker_fences": {},
                "subject_create_recovery_fences": {},
                "workspace_owners": {},
                "assignments": [],
                "execution": [],
                "diagnostics": []
            }))
            .unwrap(),
        )
        .unwrap();
        let before = std::fs::read(root.join("runtime.json")).unwrap();
        run_migration_command(vec![
            "migrate".to_string(),
            "--dry-run".to_string(),
            "--runtime-id".to_string(),
            "local".to_string(),
            "--store".to_string(),
            "fs".to_string(),
            "--fs-root".to_string(),
            temp.path().display().to_string(),
            "--fs-runtime-dir".to_string(),
            root.display().to_string(),
        ])
        .unwrap();
        assert_eq!(std::fs::read(root.join("runtime.json")).unwrap(), before);
    }

    #[test]
    fn migration_dry_run_rejects_retained_schema_that_cannot_decode_as_current() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime");
        std::fs::create_dir_all(root.join("workers")).unwrap();
        std::fs::write(
            root.join("runtime.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "schema_version": 21,
                "display_name": "local",
                "backend": "fs_store",
                "status": 3,
                "next_diagnostic_id": 1,
                "config_bundles": {},
                "workspace_owners": {},
                "diagnostics": []
            }))
            .unwrap(),
        )
        .unwrap();
        let before = std::fs::read(root.join("runtime.json")).unwrap();
        let error = run_migration_command(vec![
            "migrate".to_string(),
            "--dry-run".to_string(),
            "--runtime-id".to_string(),
            "local".to_string(),
            "--store".to_string(),
            "fs".to_string(),
            "--fs-root".to_string(),
            temp.path().display().to_string(),
            "--fs-runtime-dir".to_string(),
            root.display().to_string(),
        ])
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("decode migrated Runtime snapshot")
        );
        assert_eq!(std::fs::read(root.join("runtime.json")).unwrap(), before);
    }

    #[test]
    fn runtime_identity_with_no_trusted_workspace_does_not_disable_request_authentication() {
        let temp = tempfile::tempdir().unwrap();
        let config = ProcessConfig {
            fs_root: Some(temp.path().to_path_buf()),
            ..ProcessConfig::default().unwrap()
        };
        let path = runtime_auth_path(&config);
        write_runtime_auth_file(
            &path,
            &RuntimeAuthFile {
                identity: Some(RuntimeIdentityMaterial::generate("runtime-test").unwrap()),
                ..RuntimeAuthFile::default()
            },
        )
        .unwrap();
        // Obsolete evidence is neither a startup prerequisite nor live authority.
        let evidence = path.with_extension("workspace-verifications.json");
        std::fs::write(&evidence, "obsolete evidence, not even valid JSON").unwrap();
        let auth = load_workspace_runtime_http_auth(&config).unwrap().unwrap();
        assert_eq!(auth.runtime_id, "runtime-test");
        assert!(!auth.verifier.has_active_workspace_issuer("workspace-a"));
        assert_eq!(
            std::fs::read_to_string(&evidence).unwrap(),
            "obsolete evidence, not even valid JSON"
        );
    }

    #[test]
    fn workspace_issuer_trust_cli_persists_across_reload_and_writes_private_mode() {
        use server_api::WorkspacePublicIdentityBundle;
        use sha2::{Digest as _, Sha256};

        let temp = tempfile::tempdir().unwrap();
        let identity = RuntimeIdentityMaterial::generate("WK-1").unwrap();
        let public_key = decode_public_key(&identity.public_key).unwrap();
        let fingerprint = Sha256::digest(public_key);
        let fingerprint = format!(
            "sha256:{}",
            fingerprint
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        let bundle_path = temp.path().join("workspace-public.json");
        std::fs::write(
            &bundle_path,
            serde_json::to_vec(&WorkspacePublicIdentityBundle {
                workspace_id: "workspace-1".to_string(),
                backend_url: "https://backend.example.test".to_string(),
                key_id: "WK-1".to_string(),
                algorithm: "ed25519".to_string(),
                public_key: identity.public_key,
                public_key_fingerprint: fingerprint,
            })
            .unwrap(),
        )
        .unwrap();

        run_trust_workspace_command(VecDeque::from([
            "add".to_string(),
            "--bundle".to_string(),
            bundle_path.to_string_lossy().into_owned(),
            "--fs-root".to_string(),
            temp.path().to_string_lossy().into_owned(),
        ]))
        .unwrap();
        let config = ProcessConfig {
            fs_root: Some(temp.path().to_path_buf()),
            ..ProcessConfig::default().unwrap()
        };
        let path = runtime_auth_path(&config);
        let first = read_runtime_auth_file(&path).unwrap();
        assert_eq!(first.workspace_issuers.len(), 1);
        assert!(!first.workspace_issuers[0].trust_id.is_empty());
        run_trust_workspace_command(VecDeque::from([
            "add".to_string(),
            "--bundle".to_string(),
            bundle_path.to_string_lossy().into_owned(),
            "--fs-root".to_string(),
            temp.path().to_string_lossy().into_owned(),
        ]))
        .unwrap();
        let replay = read_runtime_auth_file(&path).unwrap();
        assert_eq!(
            replay.workspace_issuers[0].trust_id,
            first.workspace_issuers[0].trust_id
        );

        let replacement = RuntimeIdentityMaterial::generate("WK-2").unwrap();
        let public_key = decode_public_key(&replacement.public_key).unwrap();
        let fingerprint = Sha256::digest(public_key);
        let fingerprint = format!(
            "sha256:{}",
            fingerprint
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        std::fs::write(
            &bundle_path,
            serde_json::to_vec(&WorkspacePublicIdentityBundle {
                workspace_id: "workspace-1".to_string(),
                backend_url: "https://backend.example.test".to_string(),
                key_id: "WK-2".to_string(),
                algorithm: "ed25519".to_string(),
                public_key: replacement.public_key,
                public_key_fingerprint: fingerprint,
            })
            .unwrap(),
        )
        .unwrap();
        for command in ["replace", "show", "list"] {
            let mut args = VecDeque::from([command.to_string()]);
            match command {
                "replace" => {
                    args.push_back("--bundle".to_string());
                    args.push_back(bundle_path.to_string_lossy().into_owned());
                }
                "show" => {
                    args.push_back("--workspace-id".to_string());
                    args.push_back("workspace-1".to_string());
                }
                "list" => {}
                _ => unreachable!(),
            }
            args.push_back("--fs-root".to_string());
            args.push_back(temp.path().to_string_lossy().into_owned());
            run_trust_workspace_command(args).unwrap();
        }
        run_trust_workspace_command(VecDeque::from([
            "revoke".to_string(),
            "--workspace-id".to_string(),
            "workspace-1".to_string(),
            "--fs-root".to_string(),
            temp.path().to_string_lossy().into_owned(),
        ]))
        .unwrap();
        let revoked = read_runtime_auth_file(&path).unwrap();
        assert_ne!(
            revoked.workspace_issuers[0].trust_id,
            first.workspace_issuers[0].trust_id
        );
        assert_eq!(
            revoked.workspace_issuers[0].state,
            worker_runtime::workspace_issuer::WorkspaceIssuerTrustState::Revoked
        );

        let oversized_bundle = temp.path().join("oversized-public-bundle.json");
        std::fs::write(
            &oversized_bundle,
            vec![b'x'; MAX_WORKSPACE_IDENTITY_BUNDLE_BYTES as usize + 1],
        )
        .unwrap();
        let error = read_workspace_identity_bundle(&oversized_bundle)
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "Workspace signing public identity bundle is too large"
        );
        assert!(!error.contains(&oversized_bundle.to_string_lossy().into_owned()));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn corrupt_workspace_issuer_trust_fails_closed_without_echoing_store_content() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runtime-auth.toml");
        let private_marker = "private-key-material-must-not-appear";
        std::fs::write(
            &path,
            format!("identity = {{ private_key_pkcs8 = \"{private_marker}\" }}\n[[workspace_issuers]]\nworkspace_id = []\n"),
        )
        .unwrap();
        let error = read_runtime_auth_file(&path).unwrap_err().to_string();
        assert_eq!(error, "runtime auth store is corrupt");
        assert!(!error.contains(private_marker));
        assert!(!error.contains(&path.to_string_lossy().into_owned()));
    }

    #[test]
    fn trust_workspace_errors_and_pagination_are_bounded_and_secret_free() {
        let temp = tempfile::tempdir().unwrap();
        let secret_path = "/private/operator/path/must-not-appear";
        for args in [
            VecDeque::from([secret_path.to_string()]),
            VecDeque::from([
                "show".to_string(),
                "--workspace-id".to_string(),
                secret_path.to_string(),
                "--fs-root".to_string(),
                temp.path().to_string_lossy().into_owned(),
            ]),
            VecDeque::from([
                "list".to_string(),
                secret_path.to_string(),
                "--fs-root".to_string(),
                temp.path().to_string_lossy().into_owned(),
            ]),
        ] {
            let error = run_trust_workspace_command(args).unwrap_err().to_string();
            assert!(
                !error.contains(secret_path),
                "unexpected diagnostic: {error}"
            );
        }

        let mut page_args = VecDeque::from([
            "--offset".to_string(),
            "2".to_string(),
            "--limit=7".to_string(),
            "--fs-root".to_string(),
            temp.path().to_string_lossy().into_owned(),
        ]);
        let (_, offset, limit) = parse_trust_workspace_list_flags(&mut page_args).unwrap();
        assert_eq!((offset, limit), (2, 7));
        let error = parse_trust_workspace_list_flags(&mut VecDeque::from([
            "--limit".to_string(),
            "101".to_string(),
        ]))
        .unwrap_err()
        .to_string();
        assert_eq!(error, "invalid trust-workspace list arguments");
    }

    #[tokio::test]
    async fn pre_id_issuer_migration_preserves_saved_permission_for_ordinary_signed_ping() {
        use sha2::{Digest as _, Sha256};
        use tower::ServiceExt;
        use worker_runtime::workspace_issuer::{
            WorkspaceCapabilityClaims, issue_workspace_capability_token,
            workspace_request_body_digest,
        };

        let identity = RuntimeIdentityMaterial::generate("WK-legacy").unwrap();
        let public_key = decode_public_key(&identity.public_key).unwrap();
        let fingerprint = format!(
            "sha256:{}",
            Sha256::digest(public_key)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        for state in ["active", "revoked"] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("runtime-auth.toml");
            // These frozen field spellings prove the persisted pre-ID boundary.
            let legacy = serde_json::json!({
                "workspace_id": "workspace-1",
                "backend_url": "https://backend.example.test",
                "key_id": "WK-legacy",
                "algorithm": "ed25519",
                "public_key": identity.public_key,
                "public_key_fingerprint": fingerprint,
                "identity_revision": 7,
                "trust_generation": 9,
                "state": state,
                "registered_at_unix": 10,
                "updated_at_unix": 20,
            });
            let original_record = toml::Value::try_from(&legacy).unwrap();
            let document = serde_json::json!({"workspace_issuers": [legacy]});
            std::fs::write(&path, toml::to_string(&document).unwrap()).unwrap();

            let migrated = read_runtime_auth_file(&path).unwrap();
            let expected_state = if state == "active" {
                WorkspaceIssuerTrustState::Active
            } else {
                WorkspaceIssuerTrustState::Revoked
            };
            let record = &migrated.workspace_issuers[0];
            assert_eq!(record.state, expected_state);
            assert_eq!(record.workspace_id, "workspace-1");
            assert_eq!(record.backend_url, "https://backend.example.test");
            assert_eq!(record.key_id, "WK-legacy");
            assert_eq!(record.public_key, identity.public_key);
            assert_eq!(record.public_key_fingerprint, fingerprint);
            assert_eq!(record.registered_at_unix, 10);
            assert_eq!(record.updated_at_unix, 20);
            // Migration is durably saved by the loader itself, not just by a later write.
            assert_eq!(read_runtime_auth_file(&path).unwrap(), migrated);
            let claims = WorkspaceCapabilityClaims {
                issuer: record.backend_url.clone(),
                issuer_workspace_id: record.workspace_id.clone(),
                issuer_key_id: record.key_id.clone(),
                issuer_public_key_fingerprint: record.public_key_fingerprint.clone(),
                runtime_id: "runtime-test".into(),
                worker_id: None,
                operation: worker_runtime::http_server::RUNTIME_PING_PERMISSION.into(),
                method: "GET".into(),
                path_and_query: "/v1/ping".into(),
                body_digest: workspace_request_body_digest(&[]),
                iat: i64::try_from(worker_runtime::auth::unix_now_seconds()).unwrap(),
                exp: i64::try_from(worker_runtime::auth::unix_now_seconds()).unwrap() + 60,
                jti: uuid::Uuid::now_v7().to_string(),
            };
            let token = issue_workspace_capability_token(&identity.signing_key().unwrap(), &claims)
                .unwrap();
            let app = worker_runtime::http_server::runtime_http_router_with_workspace_auth(
                Runtime::new_memory(), None, WorkspaceRuntimeHttpAuth {
                    runtime_id: "runtime-test".into(),
                    verifier: WorkspaceCapabilityVerifier::new(migrated.workspace_issuers.clone(),
                        Arc::new(worker_runtime::workspace_issuer::InMemoryWorkspaceClaimReplayProtection::default())).unwrap(),
                },
            );
            let response = app
                .oneshot(
                    axum::http::Request::builder()
                        .uri("/v1/ping")
                        .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"))
                        .header(
                            worker_runtime::http_server::RUNTIME_WORKSPACE_SCOPE_HEADER,
                            "workspace-1",
                        )
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(
                status,
                if state == "active" {
                    axum::http::StatusCode::OK
                } else {
                    axum::http::StatusCode::UNAUTHORIZED
                },
                "{state}: {}",
                String::from_utf8_lossy(&body)
            );
            if state == "active" {
                let ping: runtime_api::RuntimePingResponse = serde_json::from_slice(&body).unwrap();
                assert_eq!(ping.runtime_id, "runtime-test");
            } else {
                let error: worker_runtime::http_server::RuntimeHttpErrorResponse =
                    serde_json::from_slice(&body).unwrap();
                assert_eq!(error.error.code, "unauthorized");
                assert!(error.error.message.contains("revoked"));
            }
            assert_eq!(migrated.archived_legacy_issuers.len(), 1);
            let archived: toml::Value =
                toml::from_str(&migrated.archived_legacy_issuers[0]).unwrap();
            assert_eq!(archived, original_record);
            write_runtime_auth_file(&path, &migrated).unwrap();
            assert_eq!(read_runtime_auth_file(&path).unwrap(), migrated);
            if state == "active" {
                // A current saved Revoked record stays revoked even if its archived
                // pre-ID source was Active. Never guess revocation provenance.
                let mut saved_revoked = migrated.clone();
                saved_revoked.workspace_issuers[0].state = WorkspaceIssuerTrustState::Revoked;
                write_runtime_auth_file(&path, &saved_revoked).unwrap();
                assert_eq!(read_runtime_auth_file(&path).unwrap(), saved_revoked);
            }
        }
    }

    #[test]
    fn oversized_runtime_auth_store_fails_closed_before_parsing() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runtime-auth.toml");
        std::fs::write(&path, vec![b'x'; MAX_RUNTIME_AUTH_FILE_BYTES as usize + 1]).unwrap();
        assert_eq!(
            read_runtime_auth_file(&path).unwrap_err().to_string(),
            "runtime auth store is too large"
        );
    }

    #[test]
    fn legacy_server_trust_entries_are_dropped_when_auth_store_is_rewritten() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runtime-auth.toml");
        let identity = RuntimeIdentityMaterial::generate("runtime-a").unwrap();
        std::fs::write(
            &path,
            format!(
                "identity = {{ identity_id = \"{}\", private_key = \"{}\", public_key = \"{}\" }}\n[[trusted_servers]]\nserver_id = \"removed\"\npublic_key = \"removed\"\n",
                identity.identity_id, identity.private_key, identity.public_key
            ),
        )
        .unwrap();
        let auth = read_runtime_auth_file(&path).unwrap();
        write_runtime_auth_file(&path, &auth).unwrap();
        let rewritten = std::fs::read_to_string(path).unwrap();
        assert!(!rewritten.contains("trusted_servers"));
        assert!(!rewritten.contains("server_id"));
        assert!(rewritten.contains("identity_id = \"runtime-a\""));
    }

    #[test]
    fn removed_server_trust_command_is_rejected() {
        let error = run_auth_command(vec!["trust-server".to_owned(), "list".to_owned()])
            .unwrap_err()
            .to_string();
        assert_eq!(error, "unknown auth command `trust-server`");
    }

    #[test]
    fn runtime_startup_binds_auth_identity_before_resource_use() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = ProcessConfig {
            fs_root: Some(temp.path().to_path_buf()),
            ..ProcessConfig::default().unwrap()
        };
        config.http.store = RuntimeHttpStoreSelection::Memory;
        let identity = RuntimeIdentityMaterial::generate("runtime-startup").unwrap();
        write_runtime_auth_file(
            &runtime_auth_path(&config),
            &RuntimeAuthFile {
                identity: Some(identity),
                workspace_issuers: Vec::new(),
                archived_legacy_issuers: Vec::new(),
            },
        )
        .unwrap();

        let runtime = build_runtime(&config, workdir::CommandHost::unconfined()).unwrap();

        runtime.bind_runtime_identity("runtime-startup").unwrap();
        assert!(runtime.bind_runtime_identity("other-runtime").is_err());
    }

    #[test]
    fn workspace_resource_endpoints_are_derived_per_issuer() {
        assert_eq!(
            workspace_backend_resource_endpoint("https://backend.example/", "workspace-a"),
            "https://backend.example/api/runtime/v1/workspaces/workspace-a/resources/fetch"
        );
        assert_ne!(
            workspace_backend_resource_endpoint("https://backend.example", "workspace-a"),
            workspace_backend_resource_endpoint("https://backend.example", "workspace-b")
        );
    }

    #[test]
    fn no_store_disables_runtime_catalog_persistence() {
        let config = parse_args(["--no-store"]).unwrap().unwrap();
        assert!(matches!(
            config.http.store,
            RuntimeHttpStoreSelection::Memory
        ));
    }
}
