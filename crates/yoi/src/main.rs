//! Parses product commands and dispatches to typed client/TUI/Runtime entry points.
//!
//! Binary-name and top-level argument interpretation stay here, separate from
//! execution in lower-level crates.

mod cli_connection;
mod local_cli;
mod mcp_cli;
mod plugin_cli;
mod prune_report;
mod session_cli;
mod subject_cli;
mod ticket_cli;
mod worker_cleanup_cli;
mod workspace_bootstrap;

use yoi::{config_cli, workdir_share};

use std::collections::BTreeMap;
use std::fmt;
#[cfg(test)]
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use cli_connection::{
    CliCommand, CliConnectionResolver, ClientConfigCliConnectionResolver, ClientDefaultConnection,
    backend_target_option_error_for_local_command, is_backend_target_option,
    resolve_backend_cli_connection, resolve_connection_aware_cli_connection,
    resolve_local_cli_connection,
};
use client::{BackendAuthTarget, Target, TargetKind, start_device_login, wait_for_device_login};
use serde::Deserialize;
use tui::{BackendWorkerPickerIntent, LaunchMode, LaunchOptions};
use workspace_bootstrap::{
    InitOptions, WorkspaceCreateOptions, discover_repository_root, run_init, run_workspace_create,
    select_backend_workspace_for_repository, workspace_creation_message,
};

#[derive(Debug)]
enum Mode {
    Help,
    ResumeHelp,
    WorkersHelp,
    Mcp(mcp_cli::McpCliCommand),
    Plugin(plugin_cli::PluginCliCommand),
    PluginCatalog {
        command: plugin_cli::PluginCatalogCommand,
        args: plugin_cli::PluginCliArgs,
        target: client::ResolvedTarget,
    },
    Session(session_cli::SessionCli),
    Subject {
        cli: subject_cli::SubjectCli,
        target: Box<dyn Target>,
    },
    WorkerCleanup(worker_cleanup_cli::WorkerCleanupCli),
    Ticket {
        cli: ticket_cli::TicketCli,
        target: client::ResolvedTarget,
    },
    Login {
        backend_url: String,
        no_wait: bool,
    },
    Config {
        options: Option<config_cli::Options>,
        backend: String,
        workspace: String,
    },
    Init(InitOptions),
    WorkspaceHelp,
    WorkspaceCreate(WorkspaceCreateOptions),
    WorkdirHelp,
    WorkdirShare(workdir_share::WorkdirShareOptions),
    LocalHelp(&'static str),
    LocalServe {
        options: local_cli::ServeOptions,
        state_dir: PathBuf,
    },
    LocalAttach(PathBuf),
    Keys,
    SetupModel,
    Tui {
        target: Box<dyn Target>,
        mode: LaunchMode,
        workspace_root: PathBuf,
    },
}

#[derive(Debug)]
struct ParseError(String);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ParseError {}

fn main() -> ExitCode {
    start_cli(parse_args)
}

fn start_cli(parse: impl FnOnce() -> Result<Mode, ParseError>) -> ExitCode {
    let mode = match parse() {
        Ok(mode) => mode,
        Err(e) => {
            eprintln!("yoi: {e}");
            eprintln!("try `yoi --help` for usage.");
            return ExitCode::FAILURE;
        }
    };

    run(mode)
}

#[tokio::main]
async fn run(mode: Mode) -> ExitCode {
    match mode {
        Mode::Help => {
            print_help();
            ExitCode::SUCCESS
        }
        Mode::ResumeHelp => {
            print_resume_help();
            ExitCode::SUCCESS
        }
        Mode::WorkersHelp => {
            print_workers_help();
            ExitCode::SUCCESS
        }
        Mode::Login {
            backend_url,
            no_wait,
        } => match run_login(&backend_url, no_wait).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("yoi login: {e}");
                ExitCode::FAILURE
            }
        },
        Mode::Config {
            options,
            backend,
            workspace,
        } => {
            let Some(options) = options else {
                print!("{}", config_cli::HELP);
                return ExitCode::SUCCESS;
            };
            let api = match client::BackendApiClient::from_stored_token(&backend) {
                Ok(api) => api,
                Err(_) => {
                    eprintln!(
                        "yoi config: cannot load Backend credentials; use yoi login for the selected Backend"
                    );
                    return ExitCode::from(5);
                }
            };
            let api = match client::backend_configuration::configuration_adoption_client(&api) {
                Ok(api) => api,
                Err(_) => {
                    eprintln!("yoi config: cannot construct Backend connection");
                    return ExitCode::from(2);
                }
            };
            match config_cli::run(&api, &backend, &workspace, &options).await {
                Ok(output) => {
                    print!("{output}");
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("yoi config: {error}");
                    ExitCode::from(error.exit_code)
                }
            }
        }
        Mode::Init(options) => match run_init(options).await {
            Ok(workspace) => {
                println!("{}", workspace_creation_message(&workspace));
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("yoi init: {error}");
                ExitCode::FAILURE
            }
        },
        Mode::WorkspaceHelp => {
            print!("{WORKSPACE_HELP}");
            ExitCode::SUCCESS
        }
        Mode::WorkspaceCreate(options) => match run_workspace_create(options).await {
            Ok(workspace) => {
                println!("{}", workspace_creation_message(&workspace));
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("yoi workspace create: {error}");
                ExitCode::FAILURE
            }
        },
        Mode::WorkdirHelp => {
            print_workdir_help();
            ExitCode::SUCCESS
        }
        Mode::WorkdirShare(options) => match run_workdir_share(options).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("yoi workdir share: {error}");
                ExitCode::FAILURE
            }
        },
        Mode::Mcp(command) => match mcp_cli::run(command) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("yoi mcp: {e}");
                ExitCode::FAILURE
            }
        },
        Mode::Plugin(command) => match plugin_cli::run(command) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("yoi plugin: {e}");
                ExitCode::FAILURE
            }
        },
        Mode::PluginCatalog {
            command,
            args,
            target,
        } => {
            let output = plugin_cli::run_catalog(command, args, target).await;
            print!("{}", output.stdout);
            if output.success {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Mode::Subject { cli, target } => {
            let result = if cli == subject_cli::SubjectCli::Help {
                Ok(subject_cli::HELP.to_owned())
            } else {
                match target.spawn_worker() {
                    Ok(spawn) => subject_cli::run(cli, &spawn.state_dir),
                    Err(error) => Err(Box::new(error) as Box<dyn std::error::Error>),
                }
            };
            match result {
                Ok(output) => {
                    print!("{output}");
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("yoi subject: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        Mode::Session(cli) => match session_cli::run(cli) {
            Ok(output) => {
                print!("{}", output.stdout);
                match output.status {
                    session_cli::SessionCliStatus::Success => ExitCode::SUCCESS,
                    session_cli::SessionCliStatus::Failure => ExitCode::FAILURE,
                }
            }
            Err(e) => {
                eprintln!("yoi session: {e}");
                ExitCode::FAILURE
            }
        },
        Mode::WorkerCleanup(cli) => match worker_cleanup_cli::run(cli).await {
            Ok(output) => {
                print!("{}", output.stdout);
                match output.status {
                    worker_cleanup_cli::WorkerCleanupCliStatus::Success => ExitCode::SUCCESS,
                    worker_cleanup_cli::WorkerCleanupCliStatus::Failure => ExitCode::FAILURE,
                }
            }
            Err(e) => {
                eprintln!("yoi worker: {e}");
                ExitCode::FAILURE
            }
        },
        Mode::Ticket { cli, target } => {
            match tokio::task::spawn_blocking(move || ticket_cli::run(cli, target)).await {
                Ok(Ok(output)) => {
                    print!("{}", output.stdout);
                    match output.status {
                        ticket_cli::TicketCliStatus::Success => ExitCode::SUCCESS,
                        ticket_cli::TicketCliStatus::Failure => ExitCode::FAILURE,
                    }
                }
                Ok(Err(e)) => {
                    eprintln!("yoi ticket: {e}");
                    ExitCode::FAILURE
                }
                Err(e) => {
                    eprintln!("yoi ticket: execution task failed: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Mode::LocalHelp(help) => {
            print!("{help}");
            ExitCode::SUCCESS
        }
        Mode::LocalServe { options, state_dir } => {
            match local_cli::run_serve(options, state_dir).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("yoi --local serve: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        Mode::LocalAttach(endpoint) => match standalone::run_unix_client(endpoint).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("yoi --local attach: {error}");
                ExitCode::FAILURE
            }
        },
        Mode::Keys => tui::keys::launch().await,
        Mode::SetupModel => tui::setup_model::launch().await,
        Mode::Tui {
            target,
            mode,
            workspace_root,
        } => {
            tui::launch(LaunchOptions {
                target,
                mode,
                workspace_root,
            })
            .await
        }
    }
}

#[derive(Debug, Default, Clone)]
struct TargetSelection {
    explicit_local: bool,
    backend_url: Option<String>,
    workspace_id: Option<String>,
}

fn resolve_tui_target<R: CliConnectionResolver + ?Sized>(
    connection_resolver: &R,
    command: CliCommand,
    selection: &TargetSelection,
    workspace_root: &Path,
) -> Result<Box<dyn Target>, ParseError> {
    if selection.explicit_local {
        return resolve_connection_aware_cli_connection(
            connection_resolver,
            command,
            true,
            None,
            selection.workspace_id.as_deref(),
        );
    }

    if selection.workspace_id.is_none() {
        if selection.backend_url.is_none()
            && let Ok(target) = resolve_connection_aware_cli_connection(
                connection_resolver,
                command,
                false,
                None,
                None,
            )
            && target.kind() == TargetKind::Standalone
        {
            return Ok(target);
        }

        let (base_url, workspace_id) = connection_resolver
            .select_workspace_for_repository(selection.backend_url.as_deref(), workspace_root)?;
        return resolve_connection_aware_cli_connection(
            connection_resolver,
            command,
            false,
            Some(base_url),
            Some(&workspace_id),
        );
    }

    resolve_connection_aware_cli_connection(
        connection_resolver,
        command,
        selection.explicit_local,
        selection.backend_url.clone(),
        selection.workspace_id.as_deref(),
    )
}

fn parse_top_level_target_selection(
    args: &[String],
) -> Result<(TargetSelection, &[String]), ParseError> {
    let mut selection = TargetSelection::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--local" => {
                if selection.backend_url.is_some() {
                    return Err(ParseError(
                        "--local and --backend are mutually exclusive".to_string(),
                    ));
                }
                selection.explicit_local = true;
                i += 1;
            }
            "--backend" => {
                if selection.backend_url.is_some() {
                    return Err(ParseError(
                        "--backend must not be provided more than once".to_string(),
                    ));
                }
                if selection.explicit_local {
                    return Err(ParseError(
                        "--local and --backend are mutually exclusive".to_string(),
                    ));
                }
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| ParseError("--backend requires a URL".to_string()))?;
                if value.starts_with('-') || value.is_empty() {
                    return Err(ParseError("--backend requires a URL".to_string()));
                }
                selection.backend_url = Some(value.clone());
                i += 2;
            }
            "--workspace-id" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| ParseError("--workspace-id requires a value".to_string()))?;
                if value.starts_with('-') || value.is_empty() {
                    return Err(ParseError("--workspace-id requires a value".to_string()));
                }
                selection.workspace_id = Some(value.clone());
                i += 2;
            }
            arg if arg.starts_with("--backend=") => {
                if selection.backend_url.is_some() {
                    return Err(ParseError(
                        "--backend must not be provided more than once".to_string(),
                    ));
                }
                if selection.explicit_local {
                    return Err(ParseError(
                        "--local and --backend are mutually exclusive".to_string(),
                    ));
                }
                let value = arg.trim_start_matches("--backend=");
                if value.is_empty() {
                    return Err(ParseError("--backend requires a URL".to_string()));
                }
                selection.backend_url = Some(value.to_string());
                i += 1;
            }
            arg if arg.starts_with("--workspace-id=") => {
                let value = arg.trim_start_matches("--workspace-id=");
                if value.is_empty() {
                    return Err(ParseError("--workspace-id requires a value".to_string()));
                }
                selection.workspace_id = Some(value.to_string());
                i += 1;
            }
            _ => break,
        }
    }
    Ok((selection, &args[i..]))
}

fn parse_args() -> Result<Mode, ParseError> {
    parse_args_from(std::env::args().skip(1))
}

fn parse_args_from<I, S>(args: I) -> Result<Mode, ParseError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let args = args.into_iter().map(Into::into).collect::<Vec<_>>();
    parse_args_slice(&args)
}

fn parse_args_slice(args: &[String]) -> Result<Mode, ParseError> {
    let resolver = ClientConfigCliConnectionResolver;
    parse_args_slice_with_connection_resolver(args, &resolver)
}

fn parse_args_slice_with_connection_resolver<R: CliConnectionResolver + ?Sized>(
    args: &[String],
    connection_resolver: &R,
) -> Result<Mode, ParseError> {
    let (target_selection, args) = parse_top_level_target_selection(args)?;
    if args.is_empty() {
        let workspace_root = current_dir()?;
        let target = resolve_tui_target(
            connection_resolver,
            CliCommand::DefaultTui,
            &target_selection,
            &workspace_root,
        )?;
        let mode = if target.kind() == client::TargetKind::Backend {
            LaunchMode::BackendSpawn
        } else {
            LaunchMode::Spawn {
                worker_name: None,
                profile: None,
                subject_id: None,
            }
        };
        return Ok(Mode::Tui {
            target,
            mode,
            workspace_root,
        });
    }

    match args[0].as_str() {
        "--help" | "-h" => return Ok(Mode::Help),
        "resume" => return parse_resume_args(&args[1..], &target_selection, connection_resolver),
        "workers" => return parse_workers_args(&args[1..], &target_selection, connection_resolver),
        "workdir" => {
            return parse_workdir_args(&args[1..], &target_selection);
        }
        "serve" | "attach" => {
            if target_selection.backend_url.is_some() || target_selection.workspace_id.is_some() {
                return Err(ParseError(format!(
                    "yoi {} is local-only and does not accept Backend selectors",
                    args[0]
                )));
            }
            if !target_selection.explicit_local {
                return Err(ParseError(format!(
                    "yoi {} requires explicit --local selection",
                    args[0]
                )));
            }
            return match local_cli::parse(&args[0], &args[1..])? {
                local_cli::LocalCli::Help(help) => Ok(Mode::LocalHelp(help)),
                local_cli::LocalCli::Attach(endpoint) => Ok(Mode::LocalAttach(endpoint)),
                local_cli::LocalCli::Serve(options) => {
                    let target =
                        resolve_local_cli_connection(connection_resolver, CliCommand::Serve)?;
                    let state_dir = target
                        .spawn_worker()
                        .map_err(|error| ParseError(error.to_string()))?
                        .state_dir;
                    Ok(Mode::LocalServe { options, state_dir })
                }
            };
        }
        "worker" => {
            if let Some(cli) = worker_cleanup_cli::parse_worker_management_args(&args[1..])
                .map_err(|e| ParseError(e.to_string()))?
            {
                let _target =
                    resolve_local_cli_connection(connection_resolver, CliCommand::WorkerCleanup)?;
                return Ok(Mode::WorkerCleanup(cli));
            }
            return Err(ParseError(
                "direct Worker execution was removed; use `yoi --local serve --socket <PATH>` (legacy metadata cleanup: `yoi worker --help`)".to_owned(),
            ));
        }
        "config" => {
            let options = config_cli::parse(&args[1..]).map_err(|e| ParseError(e.to_string()))?;
            if options.is_none() {
                return Ok(Mode::Config {
                    options,
                    backend: String::new(),
                    workspace: String::new(),
                });
            }
            if target_selection.explicit_local {
                return Err(ParseError(
                    "yoi config requires a Backend, not --local".into(),
                ));
            }
            let workspace = target_selection.workspace_id.as_deref().filter(|id| !id.trim().is_empty())
                .ok_or_else(|| ParseError("yoi config requires explicit --workspace-id; no Repository/Git discovery is used".into()))?;
            let target = resolve_backend_cli_connection(
                connection_resolver,
                CliCommand::Config,
                target_selection.backend_url.clone(),
                Some(workspace),
            )?;
            let client::ResolvedTarget::Backend { base_url, .. } =
                target.resolve().map_err(|e| ParseError(e.to_string()))?
            else {
                return Err(ParseError("yoi config requires a Backend".into()));
            };
            let backend = client::BackendOrigin::parse(&base_url)
                .map_err(|_| ParseError("invalid Backend origin".into()))?
                .as_str()
                .to_owned();
            return Ok(Mode::Config {
                options,
                backend,
                workspace: workspace.to_owned(),
            });
        }
        "subject" => {
            if target_selection.backend_url.is_some() || target_selection.workspace_id.is_some() {
                return Err(ParseError(
                    "yoi subject is local-only and does not accept Backend selectors".to_owned(),
                ));
            }
            if !target_selection.explicit_local {
                return Err(ParseError(
                    "yoi subject requires explicit --local selection".to_owned(),
                ));
            }
            let cli = subject_cli::parse(&args[1..])?;
            let target = resolve_local_cli_connection(connection_resolver, CliCommand::Subject)?;
            return Ok(Mode::Subject { cli, target });
        }
        "session" => {
            let _target = resolve_local_cli_connection(connection_resolver, CliCommand::Session)?;
            let session_cli = session_cli::parse_session_args(&args[1..])
                .map_err(|e| ParseError(e.to_string()))?;
            return Ok(Mode::Session(session_cli));
        }
        "ticket" => {
            let cli =
                ticket_cli::parse_ticket_args(&args[1..]).map_err(|e| ParseError(e.to_string()))?;
            if cli == ticket_cli::TicketCli::Help {
                return Ok(Mode::Ticket {
                    cli,
                    target: client::ResolvedTarget::Standalone,
                });
            }
            let workspace_root = current_dir()?;
            let target = resolve_tui_target(
                connection_resolver,
                CliCommand::Ticket,
                &target_selection,
                &workspace_root,
            )?
            .resolve()
            .map_err(|error| ParseError(error.to_string()))?;
            return Ok(Mode::Ticket { cli, target });
        }
        "workspace" => {
            return parse_workspace_args(&args[1..], &target_selection);
        }
        "init" => {
            if target_selection.explicit_local {
                return Err(ParseError(
                    "yoi init requires a Backend target and cannot use --local".to_string(),
                ));
            }
            if target_selection.workspace_id.is_some() {
                return Err(ParseError(
                    "yoi init creates a Workspace and does not accept --workspace-id".to_string(),
                ));
            }
            return Ok(Mode::Init(parse_init_args(
                &args[1..],
                target_selection.backend_url,
            )?));
        }
        "plugin" => {
            let cli = parse_plugin_args(&args[1..])?;
            if let plugin_cli::PluginCliCommand::Catalog { command, args } = cli {
                if target_selection.explicit_local {
                    return Err(ParseError("yoi plugin catalog requires a Backend Workspace target and cannot use --local".into()));
                }
                let target = resolve_tui_target(
                    connection_resolver,
                    CliCommand::PluginCatalog,
                    &target_selection,
                    &current_dir()?,
                )?
                .resolve()
                .map_err(|error| ParseError(error.to_string()))?;
                if matches!(target, client::ResolvedTarget::Standalone) {
                    return Err(ParseError(
                        "yoi plugin catalog requires a Backend Workspace target".into(),
                    ));
                }
                return Ok(Mode::PluginCatalog {
                    command,
                    args,
                    target,
                });
            }
            if target_selection.backend_url.is_some() || target_selection.workspace_id.is_some() {
                return Err(backend_target_option_error_for_local_command(
                    CliCommand::Plugin,
                    "--backend/--workspace-id",
                ));
            }
            // Explicit-path authoring has no connection or Workspace dependency.
            return Ok(Mode::Plugin(cli));
        }
        "login" => {
            if target_selection.explicit_local {
                return Err(ParseError(
                    "yoi login requires a Backend target and cannot use --local".to_string(),
                ));
            }
            if target_selection.workspace_id.is_some() {
                return Err(ParseError(
                    "yoi login authenticates a Backend and does not accept --workspace-id"
                        .to_string(),
                ));
            }
            let mut login_args = args[1..].to_vec();
            if let Some(backend_url) = target_selection.backend_url {
                if login_args
                    .iter()
                    .any(|arg| arg == "--backend" || arg.starts_with("--backend="))
                {
                    return Err(ParseError(
                        "--backend may be provided either before or after login, not both"
                            .to_string(),
                    ));
                }
                login_args.insert(0, backend_url);
                login_args.insert(0, "--backend".to_string());
            }
            return parse_login_args(&login_args, connection_resolver);
        }
        "mcp" => {
            let _target = resolve_local_cli_connection(connection_resolver, CliCommand::Mcp)?;
            let mcp_cli = parse_mcp_args(&args[1..])?;
            return Ok(Mode::Mcp(mcp_cli));
        }
        "panel" => {
            let panel_options = parse_panel_args(&args[1..])?;
            let target = resolve_tui_target(
                connection_resolver,
                CliCommand::Panel,
                &target_selection,
                &panel_options.workspace_root,
            )?;
            if panel_options.include_stopped {
                return Err(ParseError(
                    "yoi panel -r was a removed host-local Worker path; Backend panel restore UI is not implemented"
                        .to_string(),
                ));
            }
            if target.kind() != TargetKind::Backend {
                return Err(ParseError(
                    "yoi panel requires a Backend connection target".to_string(),
                ));
            }
            return Ok(Mode::Tui {
                target,
                mode: LaunchMode::Panel,
                workspace_root: panel_options.workspace_root,
            });
        }
        "keys" => {
            if args.len() != 1 {
                if let Some(arg) = args[1..].iter().find(|arg| is_backend_target_option(arg)) {
                    return Err(backend_target_option_error_for_local_command(
                        CliCommand::Keys,
                        arg,
                    ));
                }
                return Err(ParseError("yoi keys does not accept arguments".into()));
            }
            let _target = resolve_local_cli_connection(connection_resolver, CliCommand::Keys)?;
            return Ok(Mode::Keys);
        }
        "setup-model" => {
            if args.len() != 1 {
                if let Some(arg) = args[1..].iter().find(|arg| is_backend_target_option(arg)) {
                    return Err(backend_target_option_error_for_local_command(
                        CliCommand::SetupModel,
                        arg,
                    ));
                }
                return Err(ParseError(
                    "yoi setup-model does not accept arguments".into(),
                ));
            }
            let _target =
                resolve_local_cli_connection(connection_resolver, CliCommand::SetupModel)?;
            return Ok(Mode::SetupModel);
        }
        other if !other.starts_with('-') => {
            return Err(ParseError(format!("unknown command `{other}`")));
        }
        _ => {}
    }

    parse_console_options(args, &target_selection, connection_resolver)
}

fn parse_workdir_args(
    args: &[String],
    target_selection: &TargetSelection,
) -> Result<Mode, ParseError> {
    if target_selection.explicit_local {
        return Err(ParseError(
            "yoi workdir share requires a Backend target and cannot use --local".to_string(),
        ));
    }
    let Some((subcommand, args)) = args.split_first() else {
        return Ok(Mode::WorkdirHelp);
    };
    if matches!(subcommand.as_str(), "--help" | "-h") {
        return Ok(Mode::WorkdirHelp);
    }
    if subcommand != "share" {
        return Err(ParseError(format!(
            "unknown yoi workdir subcommand `{subcommand}`"
        )));
    }
    let mut path = None;
    let mut client_config_path = None;
    if target_selection.workspace_id.is_some() {
        return Err(ParseError(
            "yoi workdir share uses --workspace-name, not --workspace-id".into(),
        ));
    }
    let mut workspace_name = None;
    let mut backend_url = target_selection.backend_url.clone();
    let mut display_name = None;
    let mut ttl = None;
    let mut read_only = false;
    let mut read_write = false;
    let mut explicit_permission_level = None;
    let mut non_interactive = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--config" => {
                if client_config_path.is_some() {
                    return Err(ParseError("--config may only be provided once".into()));
                }
                client_config_path = Some(PathBuf::from(required_option_value(
                    args, index, "--config",
                )?));
                index += 2;
            }
            "--workspace-id" => {
                return Err(ParseError(
                    "yoi workdir share uses --workspace-name, not --workspace-id".into(),
                ));
            }
            "--workspace-name" => {
                if workspace_name.is_some() {
                    return Err(ParseError(
                        "--workspace-name may only be provided once".to_string(),
                    ));
                }
                workspace_name =
                    Some(required_option_value(args, index, "--workspace-name")?.to_string());
                index += 2;
            }
            "--backend" => {
                if backend_url.is_some() {
                    return Err(ParseError(
                        "--backend may only be provided once".to_string(),
                    ));
                }
                backend_url = Some(required_option_value(args, index, "--backend")?.to_string());
                index += 2;
            }
            "--display-name" => {
                if display_name.is_some() {
                    return Err(ParseError(
                        "--display-name may only be provided once".to_string(),
                    ));
                }
                display_name =
                    Some(required_option_value(args, index, "--display-name")?.to_string());
                index += 2;
            }
            "--ttl" => {
                if ttl.is_some() {
                    return Err(ParseError("--ttl may only be provided once".to_string()));
                }
                ttl = Some(
                    workdir_share::parse_ttl(required_option_value(args, index, "--ttl")?)
                        .map_err(|error| ParseError(format!("--ttl {error}")))?,
                );
                index += 2;
            }
            "--permission" => {
                let level = required_option_value(args, index, "--permission")?;
                if explicit_permission_level.is_some() {
                    return Err(ParseError(
                        "--permission selects one level and may only be provided once".to_string(),
                    ));
                }
                explicit_permission_level = Some(match level.to_ascii_lowercase().as_str() {
                    "read" => server_api::ExternalWorkdirPermissionLevel::Read,
                    "write" => server_api::ExternalWorkdirPermissionLevel::Write,
                    "command" => server_api::ExternalWorkdirPermissionLevel::Command,
                    _ => {
                        return Err(ParseError(format!(
                            "unknown --permission level `{level}`; expected read, write, or command"
                        )));
                    }
                });
                index += 2;
            }
            "--read-only" => {
                if read_only {
                    return Err(ParseError(
                        "--read-only may only be provided once".to_string(),
                    ));
                }
                read_only = true;
                index += 1;
            }
            "--read-write" => {
                if read_write {
                    return Err(ParseError(
                        "--read-write may only be provided once".to_string(),
                    ));
                }
                read_write = true;
                index += 1;
            }
            "--non-interactive" => {
                if non_interactive {
                    return Err(ParseError(
                        "--non-interactive may only be provided once".to_string(),
                    ));
                }
                non_interactive = true;
                index += 1;
            }
            "--help" | "-h" => return Ok(Mode::WorkdirHelp),
            option if option.starts_with('-') => {
                return Err(ParseError(format!(
                    "unknown yoi workdir share option `{option}`"
                )));
            }
            value => {
                if path.is_some() {
                    return Err(ParseError(
                        "yoi workdir share accepts exactly one directory path".to_string(),
                    ));
                }
                path = Some(PathBuf::from(value));
                index += 1;
            }
        }
    }
    if read_only && read_write {
        return Err(ParseError(
            "--read-only conflicts with --read-write".to_string(),
        ));
    }
    if explicit_permission_level.is_some() && (read_only || read_write) {
        return Err(ParseError(
            "--permission conflicts with legacy --read-only/--read-write".to_string(),
        ));
    }
    let permissions = explicit_permission_level
        .map(server_api::ExternalWorkdirPermissionLevel::permissions)
        .unwrap_or(if read_write {
            server_api::ExternalWorkdirPermissions::WRITE
        } else {
            server_api::ExternalWorkdirPermissions::READ
        });
    if non_interactive && workspace_name.is_none() {
        return Err(ParseError(
            "--non-interactive requires --workspace-name".to_string(),
        ));
    }
    if workspace_name
        .as_ref()
        .is_some_and(|name: &String| name.trim().is_empty())
    {
        return Err(ParseError("--workspace-name must not be blank".into()));
    }
    let backend_url = if backend_url.is_none() && client_config_path.is_some() {
        let config = read_workdir_share_config(client_config_path.as_deref(), None)?;
        resolve_backend_url_from_config(Some(config), None)?
    } else {
        resolve_backend_url(backend_url, None)?
    };
    Ok(Mode::WorkdirShare(workdir_share::WorkdirShareOptions {
        client_config_path,
        path: path
            .ok_or_else(|| ParseError("yoi workdir share requires a directory path".to_string()))?,
        workspace_name,
        backend_url,
        display_name: display_name.unwrap_or_else(|| "External Workdir".to_string()),
        ttl: ttl.flatten(),
        permissions,
        non_interactive,
    }))
}

const WORKSPACE_HELP: &str = "yoi workspace\n\nUsage:\n  yoi [--backend <URL>] workspace create --display-name <NAME>\n\nCreate a Workspace without an initial repository; no Git checkout is needed.\nUse `yoi init` to create a Workspace with the current Git repository.\nSelect the created Workspace with `yoi --workspace-id <ID>`; this does not require Git.\n\nOptions:\n      --display-name <NAME>  Workspace display name (required)\n  -h, --help                Print help\n";

fn parse_workspace_args(args: &[String], selection: &TargetSelection) -> Result<Mode, ParseError> {
    let Some((subcommand, args)) = args.split_first() else {
        return Ok(Mode::WorkspaceHelp);
    };
    if matches!(subcommand.as_str(), "--help" | "-h") {
        return Ok(Mode::WorkspaceHelp);
    }
    if subcommand != "create" {
        return Err(ParseError(format!(
            "unknown yoi workspace subcommand `{subcommand}`"
        )));
    }
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "--help" | "-h"))
    {
        return Ok(Mode::WorkspaceHelp);
    }
    if selection.explicit_local {
        return Err(ParseError(
            "yoi workspace create requires a Backend target and cannot use --local".to_string(),
        ));
    }
    if selection.workspace_id.is_some() {
        return Err(ParseError(
            "yoi workspace create creates a Workspace and does not accept --workspace-id"
                .to_string(),
        ));
    }
    let mut display_name = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--display-name" => {
                if display_name.is_some() {
                    return Err(ParseError(
                        "--display-name may only be provided once".to_string(),
                    ));
                }
                display_name =
                    Some(required_option_value(args, index, "--display-name")?.to_string());
                index += 2;
            }
            unknown => {
                return Err(ParseError(format!(
                    "unknown yoi workspace create option `{unknown}`"
                )));
            }
        }
    }
    let display_name = display_name.ok_or_else(|| {
        ParseError("yoi workspace create requires --display-name NAME".to_string())
    })?;
    Ok(Mode::WorkspaceCreate(WorkspaceCreateOptions {
        backend_url: resolve_backend_url(selection.backend_url.clone(), None)?,
        display_name,
        repository: None,
    }))
}

fn parse_init_args(
    args: &[String],
    explicit_backend_url: Option<String>,
) -> Result<InitOptions, ParseError> {
    let mut display_name = None;
    let mut repository_key = None;
    let mut repository_root = current_dir()?;
    let mut default_ref = None;
    let mut index = 0;
    while index < args.len() {
        let option = args[index].as_str();
        let (slot, label) = match option {
            "--display-name" => (&mut display_name, "--display-name"),
            "--repository-key" => (&mut repository_key, "--repository-key"),
            "--repository" => {
                let value = required_option_value(args, index, "--repository")?;
                repository_root = PathBuf::from(value);
                index += 2;
                continue;
            }
            "--default-ref" => (&mut default_ref, "--default-ref"),
            "--help" | "-h" => {
                return Err(ParseError(
                    "usage: yoi [--backend URL] init --display-name NAME --repository-key KEY [--repository PATH] [--default-ref REF]"
                        .to_string(),
                ));
            }
            unknown => {
                return Err(ParseError(format!("unknown yoi init option `{unknown}`")));
            }
        };
        if slot.is_some() {
            return Err(ParseError(format!("{label} may only be provided once")));
        }
        *slot = Some(required_option_value(args, index, label)?.to_string());
        index += 2;
    }

    let repository_root = discover_repository_root(&repository_root)?;
    Ok(InitOptions {
        backend_url: resolve_backend_url(explicit_backend_url, None)?,
        display_name: display_name
            .ok_or_else(|| ParseError("yoi init requires --display-name NAME".to_string()))?,
        repository_key: repository_key
            .ok_or_else(|| ParseError("yoi init requires --repository-key KEY".to_string()))?,
        repository_root,
        default_ref,
    })
}

fn required_option_value<'a>(
    args: &'a [String],
    index: usize,
    option: &str,
) -> Result<&'a str, ParseError> {
    let value = args
        .get(index + 1)
        .filter(|value| !value.is_empty() && !value.starts_with('-'))
        .ok_or_else(|| ParseError(format!("{option} requires a value")))?;
    Ok(value)
}

fn set_subject_selector(selector: &mut Option<String>, value: &str) -> Result<(), ParseError> {
    if selector.is_some() {
        return Err(ParseError(
            "--subject must not be provided more than once".to_owned(),
        ));
    }
    if value.trim().is_empty() || value.starts_with('-') {
        return Err(ParseError("--subject requires a nonempty ID".to_owned()));
    }
    *selector = Some(value.to_owned());
    Ok(())
}

fn parse_console_options<R: CliConnectionResolver + ?Sized>(
    args: &[String],
    target_selection: &TargetSelection,
    connection_resolver: &R,
) -> Result<Mode, ParseError> {
    let mut workspace_root = current_dir()?;
    let mut worker_name = None;
    let mut profile = None;
    let mut subject_id = None;
    let mut runtime_id = None;
    let mut worker_id = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--worker" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| ParseError("--worker requires a name".to_string()))?;
                if value.starts_with('-') || value.is_empty() {
                    return Err(ParseError("--worker requires a name".to_string()));
                }
                worker_name = Some(value.clone());
                i += 2;
            }
            "--workspace" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| ParseError("--workspace requires a path".to_string()))?;
                if value.starts_with('-') || value.is_empty() {
                    return Err(ParseError("--workspace requires a path".to_string()));
                }
                workspace_root = PathBuf::from(value);
                i += 2;
            }
            "--subject" => {
                let value = required_option_value(args, i, "--subject")?;
                set_subject_selector(&mut subject_id, value)?;
                i += 2;
            }
            arg if arg.starts_with("--subject=") => {
                set_subject_selector(&mut subject_id, &arg["--subject=".len()..])?;
                i += 1;
            }
            "--profile" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| ParseError("--profile requires a name".to_string()))?;
                if value.starts_with('-') || value.is_empty() {
                    return Err(ParseError("--profile requires a name".to_string()));
                }
                profile = Some(value.clone());
                i += 2;
            }
            "--runtime-id" | "--runtime" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| ParseError("--runtime-id requires a value".to_string()))?;
                if value.starts_with('-') || value.is_empty() {
                    return Err(ParseError("--runtime-id requires a value".to_string()));
                }
                runtime_id = Some(value.clone());
                i += 2;
            }
            "--worker-id" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| ParseError("--worker-id requires a value".to_string()))?;
                if value.starts_with('-') || value.is_empty() {
                    return Err(ParseError("--worker-id requires a value".to_string()));
                }
                worker_id = Some(value.clone());
                i += 2;
            }
            arg if arg.starts_with("--worker=") => {
                let value = arg.trim_start_matches("--worker=");
                if value.is_empty() {
                    return Err(ParseError("--worker requires a name".to_string()));
                }
                worker_name = Some(value.to_string());
                i += 1;
            }
            arg if arg.starts_with("--workspace=") => {
                let value = arg.trim_start_matches("--workspace=");
                if value.is_empty() {
                    return Err(ParseError("--workspace requires a path".to_string()));
                }
                workspace_root = PathBuf::from(value);
                i += 1;
            }
            arg if arg.starts_with("--profile=") => {
                let value = arg.trim_start_matches("--profile=");
                if value.is_empty() {
                    return Err(ParseError("--profile requires a name".to_string()));
                }
                profile = Some(value.to_string());
                i += 1;
            }
            arg if arg.starts_with("--runtime-id=") => {
                let value = arg.trim_start_matches("--runtime-id=");
                if value.is_empty() {
                    return Err(ParseError("--runtime-id requires a value".to_string()));
                }
                runtime_id = Some(value.to_string());
                i += 1;
            }
            arg if arg.starts_with("--runtime=") => {
                let value = arg.trim_start_matches("--runtime=");
                if value.is_empty() {
                    return Err(ParseError("--runtime-id requires a value".to_string()));
                }
                runtime_id = Some(value.to_string());
                i += 1;
            }
            arg if arg.starts_with("--worker-id=") => {
                let value = arg.trim_start_matches("--worker-id=");
                if value.is_empty() {
                    return Err(ParseError("--worker-id requires a value".to_string()));
                }
                worker_id = Some(value.to_string());
                i += 1;
            }
            arg if arg.starts_with('-') => {
                return Err(ParseError(format!("unknown argument: {arg}")));
            }
            value => {
                return Err(ParseError(format!(
                    "yoi does not accept positional argument `{value}` before a subcommand"
                )));
            }
        }
    }

    if subject_id.is_some() {
        if runtime_id.is_some() || worker_id.is_some() {
            return Err(ParseError(
                "--subject can only be used for fresh local spawn, not attach or restore"
                    .to_owned(),
            ));
        }
        if target_selection.backend_url.is_some() || target_selection.workspace_id.is_some() {
            return Err(ParseError(
                "--subject is local-only and does not accept Backend selectors".to_owned(),
            ));
        }
    }

    if worker_id.is_some() && runtime_id.is_none() {
        return Err(ParseError(
            "--worker-id requires --runtime-id for Runtime API attach".to_string(),
        ));
    }
    if (runtime_id.is_some() || worker_id.is_some()) && (worker_name.is_some() || profile.is_some())
    {
        return Err(ParseError(
            "Runtime API target cannot be combined with --worker or --profile".to_string(),
        ));
    }

    let target = if subject_id.is_some() {
        // A local Subject selector must never trigger Backend Workspace discovery.
        let target = resolve_connection_aware_cli_connection(
            connection_resolver,
            CliCommand::DefaultTui,
            target_selection.explicit_local,
            None,
            None,
        )?;
        if target.kind() != TargetKind::Standalone {
            return Err(ParseError(
                "--subject requires a local target; use --local".to_owned(),
            ));
        }
        target
    } else {
        resolve_tui_target(
            connection_resolver,
            CliCommand::DefaultTui,
            target_selection,
            &workspace_root,
        )?
    };

    if target.kind() == TargetKind::Standalone {
        if runtime_id.is_some() || worker_id.is_some() {
            return Err(ParseError(
                "Standalone does not accept Backend Runtime selectors; use --backend with --runtime-id/--worker-id"
                    .to_string(),
            ));
        }
    }

    if let (Some(runtime_id), Some(worker_id)) = (runtime_id.clone(), worker_id) {
        return Ok(Mode::Tui {
            target,
            mode: LaunchMode::OpenWorker {
                runtime_id,
                worker_id,
            },
            workspace_root,
        });
    }

    if runtime_id.is_some() {
        return Ok(Mode::Tui {
            target,
            mode: LaunchMode::Workers {
                runtime_id,
                intent: BackendWorkerPickerIntent::Attach {
                    include_stopped: false,
                },
            },
            workspace_root,
        });
    }

    let mode = if target.kind() == TargetKind::Standalone {
        LaunchMode::Spawn {
            worker_name,
            profile,
            subject_id,
        }
    } else {
        if worker_name.is_some() || profile.is_some() {
            return Err(ParseError(
                "Backend target does not accept host-local Worker or profile selectors".to_string(),
            ));
        }
        LaunchMode::BackendSpawn
    };

    Ok(Mode::Tui {
        target,
        mode,
        workspace_root,
    })
}

fn parse_workers_args<R: CliConnectionResolver + ?Sized>(
    args: &[String],
    target_selection: &TargetSelection,
    connection_resolver: &R,
) -> Result<Mode, ParseError> {
    let mut workspace_root = current_dir()?;
    let mut runtime_id = None;
    let mut include_stopped = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--help" | "-h" => return Ok(Mode::WorkersHelp),
            "-r" | "--restoreable" | "--stopped" => {
                include_stopped = true;
                i += 1;
            }
            "--workspace" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| ParseError("--workspace requires a value".to_string()))?;
                if value.starts_with('-') || value.is_empty() {
                    return Err(ParseError("--workspace requires a value".to_string()));
                }
                workspace_root = PathBuf::from(value);
                i += 2;
            }
            "--runtime-id" | "--runtime" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| ParseError("--runtime-id requires a value".to_string()))?;
                if value.starts_with('-') || value.is_empty() {
                    return Err(ParseError("--runtime-id requires a value".to_string()));
                }
                runtime_id = Some(value.clone());
                i += 2;
            }
            arg if arg.starts_with("--workspace=") => {
                let value = arg.trim_start_matches("--workspace=");
                if value.is_empty() {
                    return Err(ParseError("--workspace requires a value".to_string()));
                }
                workspace_root = PathBuf::from(value);
                i += 1;
            }
            arg if arg.starts_with("--runtime-id=") => {
                let value = arg.trim_start_matches("--runtime-id=");
                if value.is_empty() {
                    return Err(ParseError("--runtime-id requires a value".to_string()));
                }
                runtime_id = Some(value.to_string());
                i += 1;
            }
            arg if arg.starts_with("--runtime=") => {
                let value = arg.trim_start_matches("--runtime=");
                if value.is_empty() {
                    return Err(ParseError("--runtime-id requires a value".to_string()));
                }
                runtime_id = Some(value.to_string());
                i += 1;
            }
            arg if arg.starts_with('-') => {
                return Err(ParseError(format!("unknown yoi workers option `{arg}`")));
            }
            value => {
                return Err(ParseError(format!(
                    "yoi workers does not accept positional argument `{value}`"
                )));
            }
        }
    }
    let target = resolve_tui_target(
        connection_resolver,
        CliCommand::Workers,
        target_selection,
        &workspace_root,
    )?;
    if target.kind() != TargetKind::Backend {
        return Err(ParseError(
            "yoi workers requires a Backend connection target; use yoi --local resume for Standalone Workers"
                .to_string(),
        ));
    }
    Ok(Mode::Tui {
        target,
        mode: LaunchMode::Workers {
            runtime_id,
            intent: BackendWorkerPickerIntent::Attach { include_stopped },
        },
        workspace_root,
    })
}

fn parse_resume_args<R: CliConnectionResolver + ?Sized>(
    args: &[String],
    target_selection: &TargetSelection,
    connection_resolver: &R,
) -> Result<Mode, ParseError> {
    let mut workspace_root = current_dir()?;
    let mut workspace_set = false;
    let mut all = false;
    let mut runtime_id = None;

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--help" | "-h" => {
                if args.len() == 1 {
                    return Ok(Mode::ResumeHelp);
                }
                return Err(ParseError(
                    "yoi resume --help does not accept other arguments".to_string(),
                ));
            }
            "--all" => {
                all = true;
                i += 1;
            }
            "--runtime-id" | "--runtime" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| ParseError("--runtime-id requires a value".to_string()))?;
                if value.starts_with('-') || value.is_empty() {
                    return Err(ParseError("--runtime-id requires a value".to_string()));
                }
                runtime_id = Some(value.clone());
                i += 2;
            }
            "--workspace" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| ParseError("--workspace requires a value".to_string()))?;
                if value.starts_with('-') {
                    return Err(ParseError("--workspace requires a value".to_string()));
                }
                workspace_root = PathBuf::from(value);
                workspace_set = true;
                i += 2;
            }
            arg if arg.starts_with("--workspace=") => {
                let value = arg.trim_start_matches("--workspace=");
                if value.is_empty() {
                    return Err(ParseError("--workspace requires a value".to_string()));
                }
                workspace_root = PathBuf::from(value);
                workspace_set = true;
                i += 1;
            }
            arg if arg.starts_with("--runtime-id=") => {
                let value = arg.trim_start_matches("--runtime-id=");
                if value.is_empty() {
                    return Err(ParseError("--runtime-id requires a value".to_string()));
                }
                runtime_id = Some(value.to_string());
                i += 1;
            }
            arg if arg.starts_with("--runtime=") => {
                let value = arg.trim_start_matches("--runtime=");
                if value.is_empty() {
                    return Err(ParseError("--runtime-id requires a value".to_string()));
                }
                runtime_id = Some(value.to_string());
                i += 1;
            }
            arg if arg.starts_with('-') => {
                return Err(ParseError(format!("unknown yoi resume option `{arg}`")));
            }
            value => {
                return Err(ParseError(format!(
                    "yoi resume does not accept positional argument `{value}`"
                )));
            }
        }
    }

    if all && workspace_set {
        return Err(ParseError(
            "yoi resume --all and --workspace are mutually exclusive".to_string(),
        ));
    }

    let target = resolve_tui_target(
        connection_resolver,
        CliCommand::Resume,
        target_selection,
        &workspace_root,
    )?;

    let mode = if target.kind() == TargetKind::Standalone {
        if runtime_id.is_some() {
            return Err(ParseError(
                "Standalone resume does not accept --runtime-id".to_string(),
            ));
        }
        LaunchMode::StandaloneResume { include_all: all }
    } else {
        if all {
            return Err(ParseError(
                "Backend resume does not accept --all; select a Runtime explicitly when needed"
                    .to_string(),
            ));
        }
        LaunchMode::Workers {
            runtime_id,
            intent: BackendWorkerPickerIntent::Resume,
        }
    };

    Ok(Mode::Tui {
        target,
        mode,
        workspace_root,
    })
}

fn current_dir() -> Result<PathBuf, ParseError> {
    std::env::current_dir()
        .map_err(|e| ParseError(format!("failed to resolve current directory: {e}")))
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ClientConfigFile {
    default_backend: Option<String>,
    default_connection: ClientDefaultConnection,
    backends: BTreeMap<String, ClientBackendConfig>,
    workspaces: BTreeMap<String, ClientWorkspaceConfig>,
    workdir: manifest::host_config::WorkdirHostConfig,
}

#[derive(Debug, Default, Deserialize)]
struct ClientConfigOverlay {
    default_backend: Option<String>,
    default_connection: Option<ClientDefaultConnection>,
    #[serde(default)]
    backends: BTreeMap<String, ClientBackendConfigOverlay>,
    #[serde(default)]
    workspaces: BTreeMap<String, ClientWorkspaceConfigOverlay>,
    workdir: Option<manifest::host_config::WorkdirHostConfig>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ClientBackendConfig {
    url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ClientBackendConfigOverlay {
    url: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ClientWorkspaceConfig {
    backend: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ClientWorkspaceConfigOverlay {
    backend: Option<String>,
}

impl ClientConfigFile {
    fn apply_overlay(&mut self, overlay: ClientConfigOverlay) {
        if let Some(default_backend) = overlay.default_backend {
            self.default_backend = Some(default_backend);
        }
        if let Some(default_connection) = overlay.default_connection {
            self.default_connection = default_connection;
        }
        if let Some(workdir) = overlay.workdir {
            self.workdir = workdir;
        }
        for (name, backend) in overlay.backends {
            let entry = self.backends.entry(name).or_default();
            if let Some(url) = backend.url {
                entry.url = Some(url);
            }
        }
        for (id, workspace) in overlay.workspaces {
            let entry = self.workspaces.entry(id).or_default();
            if let Some(backend) = workspace.backend {
                entry.backend = Some(backend);
            }
        }
    }
}

fn resolve_backend_url(
    explicit_backend_url: Option<String>,
    workspace_id: Option<&str>,
) -> Result<String, ParseError> {
    if let Some(url) = explicit_backend_url {
        return Ok(url);
    }
    resolve_backend_url_from_config(read_client_config()?, workspace_id)
}

fn resolve_backend_url_from_config(
    config: Option<ClientConfigFile>,
    workspace_id: Option<&str>,
) -> Result<String, ParseError> {
    let Some(config) = config else {
        return Err(ParseError(client_config_missing_message(workspace_id)));
    };
    let backend_name = workspace_id
        .and_then(|id| {
            config
                .workspaces
                .get(id)
                .and_then(|workspace| workspace.backend.as_deref())
        })
        .or(config.default_backend.as_deref())
        .ok_or_else(|| ParseError(client_config_missing_message(workspace_id)))?;
    let backend = config.backends.get(backend_name).ok_or_else(|| {
        ParseError(format!(
            "client config references backend `{backend_name}`, but [backends.{backend_name}] is not defined"
        ))
    })?;
    let Some(url) = backend.url.as_deref().map(str::trim) else {
        return Err(ParseError(format!(
            "client config backend `{backend_name}` must contain a url"
        )));
    };
    if url.is_empty() {
        return Err(ParseError(format!(
            "client config backend `{backend_name}` must contain a non-empty url"
        )));
    }
    Ok(url.to_string())
}

fn read_client_default_connection() -> Result<ClientDefaultConnection, ParseError> {
    Ok(read_client_config()?
        .map(|config| config.default_connection)
        .unwrap_or_default())
}

fn read_client_config() -> Result<Option<ClientConfigFile>, ParseError> {
    let path = client_global_config_path();
    read_client_config_from_global_path(path.as_deref())
}

fn read_client_config_from_global_path(
    path: Option<&Path>,
) -> Result<Option<ClientConfigFile>, ParseError> {
    let Some(path) = path else {
        return Ok(None);
    };
    let Some(overlay) = read_client_config_overlay(path)? else {
        return Ok(None);
    };
    let mut config = ClientConfigFile::default();
    config.apply_overlay(overlay);
    Ok(Some(config))
}

fn read_client_config_overlay(path: &Path) -> Result<Option<ClientConfigOverlay>, ParseError> {
    let overlay: Option<ClientConfigOverlay> =
        manifest::host_config::read_host_config(path).map_err(ParseError)?;
    if let Some(workdir) = overlay.as_ref().and_then(|config| config.workdir.as_ref()) {
        workdir.command.validate().map_err(ParseError)?;
    }
    Ok(overlay)
}

fn read_workdir_share_config(
    explicit_path: Option<&Path>,
    global_path: Option<&Path>,
) -> Result<ClientConfigFile, ParseError> {
    let config = read_client_config_from_global_path(explicit_path.or(global_path))?;
    if explicit_path.is_some() && config.is_none() {
        return Err(ParseError(
            "explicit client config does not exist; --config must name an existing client.toml"
                .into(),
        ));
    }
    Ok(config.unwrap_or_default())
}

async fn run_workdir_share(options: workdir_share::WorkdirShareOptions) -> Result<(), String> {
    let global_path = if options.client_config_path.is_none() {
        client_global_config_path()
    } else {
        None
    };
    let config = read_workdir_share_config(
        options.client_config_path.as_deref(),
        global_path.as_deref(),
    )
    .map_err(|error| error.to_string())?;
    workdir_share::run(options, config.workdir.command).await
}

fn client_global_config_path() -> Option<PathBuf> {
    manifest::paths::config_dir().map(|dir| dir.join("client.toml"))
}

fn client_config_location_message() -> String {
    match client_global_config_path() {
        Some(path) => path.display().to_string(),
        None => "<config_dir>/client.toml".to_string(),
    }
}

fn client_config_missing_message(workspace_id: Option<&str>) -> String {
    let locations = client_config_location_message();
    match workspace_id {
        Some(workspace_id) => format!(
            "Backend URL is required. Pass --backend <URL> or configure {locations} with [workspaces.{workspace_id}] backend = <name> and [backends.<name>].url"
        ),
        None => format!(
            "Backend URL is required. Pass --backend <URL> or configure default_backend in {locations}"
        ),
    }
}

fn parse_login_args<R: CliConnectionResolver + ?Sized>(
    args: &[String],
    connection_resolver: &R,
) -> Result<Mode, ParseError> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return Err(ParseError(
            "yoi login usage: yoi login [--backend <URL>] [--no-wait]".to_string(),
        ));
    }
    let mut backend_url = None;
    let mut no_wait = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--backend" => {
                if backend_url.is_some() {
                    return Err(ParseError(
                        "--backend must not be provided more than once".to_string(),
                    ));
                }
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| ParseError("--backend requires a URL".to_string()))?;
                if value.starts_with('-') || value.is_empty() {
                    return Err(ParseError("--backend requires a URL".to_string()));
                }
                backend_url = Some(value.clone());
                i += 2;
            }
            arg if arg.starts_with("--backend=") => {
                if backend_url.is_some() {
                    return Err(ParseError(
                        "--backend must not be provided more than once".to_string(),
                    ));
                }
                let value = arg.trim_start_matches("--backend=");
                if value.is_empty() {
                    return Err(ParseError("--backend requires a URL".to_string()));
                }
                backend_url = Some(value.to_string());
                i += 1;
            }
            "--no-wait" => {
                no_wait = true;
                i += 1;
            }
            other => {
                return Err(ParseError(format!(
                    "unknown yoi login argument '{other}' (try 'yoi login --help')"
                )));
            }
        }
    }
    let _target = resolve_backend_cli_connection(
        connection_resolver,
        CliCommand::Login,
        backend_url.clone(),
        None,
    )?;
    let backend_url = resolve_backend_url(backend_url, None)?;
    Ok(Mode::Login {
        backend_url,
        no_wait,
    })
}

async fn run_login(backend_url: &str, no_wait: bool) -> Result<(), ParseError> {
    let target = BackendAuthTarget::new(backend_url.to_string());
    let start = start_device_login(&target, Some("yoi cli"))
        .await
        .map_err(|error| ParseError(error.to_string()))?;
    println!("Open this URL in your browser to approve Yoi CLI login:");
    println!("  {}", start.verification_uri_complete);
    println!();
    println!("User code: {}", start.user_code);
    println!("Expires in: {} seconds", start.expires_in);
    if no_wait {
        println!("Device code: {}", start.device_code);
        println!(
            "Run without --no-wait after approving, or poll the Backend device endpoint manually."
        );
        return Ok(());
    }
    let token = wait_for_device_login(
        &target,
        &start.device_code,
        Duration::from_secs(start.interval.max(1)),
        Duration::from_secs(start.expires_in.max(1)),
    )
    .await
    .map_err(|error| ParseError(error.to_string()))?;
    let token_path = client::save_backend_token(backend_url, "Bearer", &token)
        .map_err(|error| ParseError(error.to_string()))?;
    println!(
        "Saved Backend API token for {} in {}",
        client::BackendOrigin::parse(backend_url).map_err(|error| ParseError(error.to_string()))?,
        token_path.display()
    );
    Ok(())
}

fn parse_plugin_args(args: &[String]) -> Result<plugin_cli::PluginCliCommand, ParseError> {
    let Some((subcommand, rest)) = args.split_first() else {
        return Err(ParseError(
            "yoi plugin requires an authoring or catalog command; see `yoi plugin --help`"
                .to_string(),
        ));
    };
    match subcommand.as_str() {
        "new" => {
            let (plugin_args, positional) = parse_plugin_common_args(rest)?;
            match positional.as_slice() {
                [template, destination] => Ok(plugin_cli::PluginCliCommand::New {
                    template: template.clone(),
                    destination: PathBuf::from(destination),
                    args: plugin_args,
                }),
                [] | [_] => Err(ParseError(
                    "yoi plugin new requires a template and destination".to_string(),
                )),
                _ => Err(ParseError(
                    "yoi plugin new accepts exactly a template and destination".to_string(),
                )),
            }
        }
        "check" => {
            let (plugin_args, positional) = parse_plugin_common_args(rest)?;
            match positional.as_slice() {
                [input] => Ok(plugin_cli::PluginCliCommand::Check {
                    input: PathBuf::from(input),
                    args: plugin_args,
                }),
                [] => Err(ParseError(
                    "yoi plugin check requires a plugin directory or .yoi-plugin path".to_string(),
                )),
                _ => Err(ParseError(
                    "yoi plugin check accepts exactly one plugin directory or .yoi-plugin path"
                        .to_string(),
                )),
            }
        }
        "pack" => {
            let (plugin_args, positional, output) = parse_plugin_pack_args(rest)?;
            match positional.as_slice() {
                [input] => Ok(plugin_cli::PluginCliCommand::Pack {
                    input: PathBuf::from(input),
                    output,
                    args: plugin_args,
                }),
                [] => Err(ParseError(
                    "yoi plugin pack requires a plugin directory".to_string(),
                )),
                _ => Err(ParseError(
                    "yoi plugin pack accepts exactly one plugin directory".to_string(),
                )),
            }
        }
        "upload" | "install" | "list" | "show" | "add-artifact" | "revoke" | "uninstall"
        | "operation" => {
            if rest
                .iter()
                .any(|arg| matches!(arg.as_str(), "--help" | "-h"))
            {
                return Err(ParseError(plugin_usage().to_string()));
            }
            plugin_cli::parse_catalog_args(subcommand, rest).map_err(ParseError)
        }
        "--help" | "-h" => Err(ParseError(plugin_usage().to_string())),
        other => Err(ParseError(format!(
            "unknown yoi plugin subcommand `{other}`"
        ))),
    }
}

fn parse_plugin_common_args(
    args: &[String],
) -> Result<(plugin_cli::PluginCliArgs, Vec<String>), ParseError> {
    let mut parsed = plugin_cli::PluginCliArgs::default();
    let mut positional = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "--json" => parsed.json = true,
            "--help" | "-h" => return Err(ParseError(plugin_usage().to_string())),
            _ if arg.starts_with('-') => {
                return Err(ParseError(format!("unknown yoi plugin option `{arg}`")));
            }
            _ => positional.push(arg.clone()),
        }
        index += 1;
    }
    Ok((parsed, positional))
}

fn parse_plugin_pack_args(
    args: &[String],
) -> Result<(plugin_cli::PluginCliArgs, Vec<String>, Option<PathBuf>), ParseError> {
    let mut normalized = Vec::new();
    let mut output = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--output" {
            index += 1;
            let Some(value) = args.get(index) else {
                return Err(ParseError("--output requires a value".to_string()));
            };
            output = Some(PathBuf::from(value));
        } else if let Some(value) = arg.strip_prefix("--output=") {
            if value.is_empty() {
                return Err(ParseError("--output requires a value".to_string()));
            }
            output = Some(PathBuf::from(value));
        } else {
            normalized.push(arg.clone());
        }
        index += 1;
    }
    let (plugin_args, positional) = parse_plugin_common_args(&normalized)?;
    Ok((plugin_args, positional, output))
}

fn plugin_usage() -> &'static str {
    "usage: yoi plugin new <rust-component-tool|rust-component-https-tool> <path-or-name> [--json]\n       yoi plugin check <path-or-package> [--json]\n       yoi plugin pack <path> [--output <file>] [--json]\n\nCatalog commands require a Backend Workspace target (select --backend/--workspace-id before `plugin`):\n       yoi [TARGET] plugin upload <package> [--json]\n       yoi [TARGET] plugin install --upload-id <id> --alias <alias> --operation-key <key> [--json]\n       yoi [TARGET] plugin list [--cursor <cursor>] [--limit <1..100>] [--json]\n       yoi [TARGET] plugin show <installation-id> [--json]\n       yoi [TARGET] plugin add-artifact <installation-id> --upload-id <id> --expected-last-operation-id <id> --operation-key <key> [--json]\n       yoi [TARGET] plugin revoke <installation-id> --artifact-digest <digest> --reason <reason> --expected-last-operation-id <id> --operation-key <key> [--json]\n       yoi [TARGET] plugin uninstall <installation-id> --expected-last-operation-id <id> --operation-key <key> [--json]\n       yoi [TARGET] plugin operation <operation-id> [--json]\nUpload/install only register artifacts; they do not enable or start Workers. Use the observed last_operation from show; a replay receipt is not a fresh observation. Keep the original key and exact input. Do not resend to check an uncertain mutation; use plugin operation with the original operation ID under current permissions."
}

fn parse_mcp_args(args: &[String]) -> Result<mcp_cli::McpCliCommand, ParseError> {
    let Some((subcommand, rest)) = args.split_first() else {
        return Err(ParseError(
            "yoi mcp requires `list`, `show <server>`, `tools [server]`, `resources [server]`, or `prompts [server]`".to_string(),
        ));
    };
    match subcommand.as_str() {
        "list" => {
            let (mcp_args, positional) = parse_mcp_common_args(rest)?;
            if !positional.is_empty() {
                return Err(ParseError(
                    "yoi mcp list does not accept positional arguments".to_string(),
                ));
            }
            Ok(mcp_cli::McpCliCommand::List(mcp_args))
        }
        "show" => {
            let (mcp_args, positional) = parse_mcp_common_args(rest)?;
            match positional.as_slice() {
                [server] => Ok(mcp_cli::McpCliCommand::Show {
                    server: server.clone(),
                    args: mcp_args,
                }),
                [] => Err(ParseError(
                    "yoi mcp show requires a server name".to_string(),
                )),
                _ => Err(ParseError(
                    "yoi mcp show accepts exactly one server name".to_string(),
                )),
            }
        }
        "tools" => {
            let (mcp_args, positional) = parse_mcp_common_args(rest)?;
            match positional.as_slice() {
                [] => Ok(mcp_cli::McpCliCommand::Tools {
                    server: None,
                    args: mcp_args,
                }),
                [server] => Ok(mcp_cli::McpCliCommand::Tools {
                    server: Some(server.clone()),
                    args: mcp_args,
                }),
                _ => Err(ParseError(
                    "yoi mcp tools accepts at most one server name".to_string(),
                )),
            }
        }
        "resources" => {
            let (mcp_args, positional) = parse_mcp_common_args(rest)?;
            match positional.as_slice() {
                [] => Ok(mcp_cli::McpCliCommand::Resources {
                    server: None,
                    args: mcp_args,
                }),
                [server] => Ok(mcp_cli::McpCliCommand::Resources {
                    server: Some(server.clone()),
                    args: mcp_args,
                }),
                _ => Err(ParseError(
                    "yoi mcp resources accepts at most one server name".to_string(),
                )),
            }
        }
        "prompts" => {
            let (mcp_args, positional) = parse_mcp_common_args(rest)?;
            match positional.as_slice() {
                [] => Ok(mcp_cli::McpCliCommand::Prompts {
                    server: None,
                    args: mcp_args,
                }),
                [server] => Ok(mcp_cli::McpCliCommand::Prompts {
                    server: Some(server.clone()),
                    args: mcp_args,
                }),
                _ => Err(ParseError(
                    "yoi mcp prompts accepts at most one server name".to_string(),
                )),
            }
        }
        "--help" | "-h" => Err(ParseError(mcp_usage().to_string())),
        other => Err(ParseError(format!("unknown yoi mcp command: {other}"))),
    }
}

fn parse_mcp_common_args(
    args: &[String],
) -> Result<(mcp_cli::McpCliArgs, Vec<String>), ParseError> {
    let mut mcp_args = mcp_cli::McpCliArgs::default();
    let mut positional = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--json" {
            mcp_args.json = true;
            index += 1;
        } else if arg == "--workspace" {
            let value = args
                .get(index + 1)
                .ok_or_else(|| ParseError("--workspace requires a value".to_string()))?;
            if value.starts_with('-') {
                return Err(ParseError("--workspace requires a value".to_string()));
            }
            mcp_args.workspace = Some(PathBuf::from(value));
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--workspace=") {
            if value.is_empty() {
                return Err(ParseError("--workspace requires a value".to_string()));
            }
            mcp_args.workspace = Some(PathBuf::from(value));
            index += 1;
        } else if arg == "--profile" {
            let value = args
                .get(index + 1)
                .ok_or_else(|| ParseError("--profile requires a value".to_string()))?;
            if value.starts_with('-') {
                return Err(ParseError("--profile requires a value".to_string()));
            }
            mcp_args.profile = Some(value.clone());
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--profile=") {
            if value.is_empty() {
                return Err(ParseError("--profile requires a value".to_string()));
            }
            mcp_args.profile = Some(value.to_string());
            index += 1;
        } else if arg == "--help" || arg == "-h" {
            return Err(ParseError(mcp_usage().to_string()));
        } else if arg.starts_with('-') {
            return Err(ParseError(format!("unknown yoi mcp argument: {arg}")));
        } else {
            positional.push(arg.clone());
            index += 1;
        }
    }
    Ok((mcp_args, positional))
}

fn mcp_usage() -> &'static str {
    "usage: yoi mcp list [--workspace PATH] [--profile REF] [--json]\n       yoi mcp show <server> [--workspace PATH] [--profile REF] [--json]\n       yoi mcp tools [server] [--workspace PATH] [--profile REF] [--json]\n       yoi mcp resources [server] [--workspace PATH] [--profile REF] [--json]\n       yoi mcp prompts [server] [--workspace PATH] [--profile REF] [--json]"
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PanelCliOptions {
    workspace_root: PathBuf,
    include_stopped: bool,
}

fn parse_panel_args(args: &[String]) -> Result<PanelCliOptions, ParseError> {
    let mut workspace_root: Option<PathBuf> = None;
    let mut include_stopped = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| ParseError("--workspace requires a path".to_string()))?;
                workspace_root = Some(PathBuf::from(value));
                i += 2;
            }
            arg if arg.starts_with("--workspace=") => {
                let value = arg.trim_start_matches("--workspace=");
                if value.is_empty() {
                    return Err(ParseError("--workspace requires a path".to_string()));
                }
                workspace_root = Some(PathBuf::from(value));
                i += 1;
            }
            "-r" | "--stopped" | "--restoreable" => {
                include_stopped = true;
                i += 1;
            }
            other => {
                return Err(ParseError(format!(
                    "unknown panel option `{other}`; usage: yoi [TARGET] panel [-r|--stopped] [--workspace <PATH>]"
                )));
            }
        }
    }
    Ok(PanelCliOptions {
        workspace_root: workspace_root.unwrap_or(current_dir()?),
        include_stopped,
    })
}

const TOP_LEVEL_HELP: &str = r#"yoi

Usage:
  yoi [TARGET]
  yoi [TARGET] workers [-r|--stopped] [--runtime-id <ID>]
  yoi [TARGET] resume [--all] [--runtime-id <ID>]
  yoi --backend <URL> [--workspace-id <ID>] panel
  yoi [--backend <URL>] workspace create --display-name <NAME>
  yoi [--backend <URL>] init --display-name <NAME> --repository-key <KEY> [--repository <PATH>] [--default-ref <REF>]
  yoi [--backend <URL>] login [--no-wait]
  yoi [--backend <URL>] workdir share <PATH> [--workspace-name <NAME>] [--permission <read|write|command>] [--read-only|--read-write] [--ttl <TTL>] [--display-name <NAME>] [--non-interactive]
  yoi <HOST_COMMAND> [OPTIONS]

Target selection:
      --local              Use the client-owned one-process Standalone host
      --backend <URL>      Use a Workspace Backend explicitly
      --workspace-id <ID>  Select a Backend Workspace explicitly; no Git checkout needed

  If no target is explicit, connection-aware commands use the merged client config.
  Explicit --workspace-id selects Backend even when the default connection is local.
  Without --workspace-id, Backend selection matches the current Git repository.
  `default_connection = "local"` selects Standalone; it does not enable a filesystem
  Ticket, Worker catalog, PID, socket, or subprocess authority.

Connection-aware commands:
  yoi                         Standalone: new Console. Backend: create and attach to a new Worker.
  yoi resume                  Standalone Worker picker or stopped Backend Worker picker.
  yoi workers                 Backend Workspace Worker picker.
  yoi panel                   Backend Workspace dashboard.

Console options:
      --workspace <PATH>   Standalone cwd or client display scope (defaults to cwd)
      --profile <REF>      Select the Standalone Profile recipe
      --subject <ID>       Select an existing local Subject for fresh spawn only
      --runtime-id <ID>    Backend Runtime id
      --worker-id <ID>     Backend Worker id; requires --runtime-id

Host commands:
  yoi workspace create        Create a Backend Workspace without an initial repository.
  yoi init                    Register the current Git repository as a new Backend Workspace.
  yoi workdir share           Interactively share a client-hosted External Workdir.
  keys                         Manage local model/API keys
  setup-model                  Configure a local model provider
  --local serve --socket <PATH>  Run a headless Standalone Host (serve --help for restore)
  --local attach --socket <PATH> Connect a JSONL protocol client; EOF leaves Host running
  worker delete/prune          Safely clean up legacy Worker metadata only
  ticket <COMMAND>             Manage Tickets through a Backend target
  config <COMMAND>             Pull/edit/validate/preview/push Workspace source (config --help)
  plugin <COMMAND>             Author packages or manage Backend Plugin catalog
  mcp <COMMAND>                Inspect configured MCP servers
  session <COMMAND>            Inspect/prune Standalone session logs
  --local subject <COMMAND>    Explicitly create/list local Subjects (create <ROLE>, list)

Standalone binaries:
  yoi-server         Workspace Backend server/admin CLI
  yoi-runtime        Worker Runtime server

Options:
  -h, --help                   Print help
"#;

fn print_workdir_help() {
    println!(
        "yoi workdir share\n\nUsage:\n  yoi [--backend <URL>] workdir share <PATH> [OPTIONS]\n\nThe foreground CLI provides one local directory over an authenticated outbound Backend connection.\nInteractive mode is the default: choose an accessible Workspace, one READ/WRITE/COMMAND permission level, and TTL, then explicitly confirm before any grant is created.\nREAD enables Read/Glob/Grep and related observation operations. WRITE includes READ and adds Write/Edit. COMMAND includes WRITE and READ, adds command start/status/output/cancel, and runs with the sharing CLI user's host authority; it is not sandboxed.\nUse --permission once to choose the level in automation. Legacy --read-only and --read-write retain the READ and WRITE meanings and conflict with --permission.\nOmitting --ttl means unlimited automatic lifetime, but stop, disconnect, Ctrl-C, and revoke still fail closed. TTL accepts none or unlimited for no automatic expiry, or s, m, or h suffixes from 60s through 24h.\nNo host path is sent to the Backend. Ctrl-C explicitly revokes the grant before exit.\n\nOptions:\n      --config <PATH>     Sharing CLI client.toml (default: Yoi client config path); [workdir.command] controls command protection; memory_max is optional for systemd isolation (unset: no explicit memory cap)\n      --workspace-name <NAME>  Select an exact, unique accessible Workspace name; required with --non-interactive\n      --permission <LEVEL>  Grant read, write (includes read), or command (includes write + read)\n      --read-only          Legacy alias for --permission read\n      --read-write         Legacy alias for --permission write\n      --ttl <TTL>          Automatic expiry: 60s..24h, none, or unlimited (default: none)\n      --display-name <NAME>  Backend-visible label (default: External Workdir)\n      --non-interactive    Skip all prompts including confirmation; requires --workspace-name\n                          Uses --permission (default: read) and --ttl (default: none)\n  -h, --help               Print help\n\nNon-interactive example (no TTY required; stays in the foreground):\n  yoi --backend https://backend.example workdir share ./project --workspace-name \"My Workspace\" --permission write --ttl none --display-name project --non-interactive\n"
    );
}

fn print_help() {
    println!("{TOP_LEVEL_HELP}");
}

const WORKERS_HELP: &str = r#"yoi workers

Usage:
  yoi --backend <URL> [--workspace-id <ID>] workers [-r|--stopped] [--workspace <PATH>] [--runtime-id <ID>]

Authority:
  Lists Workers from the selected Backend Workspace. Standalone Workers are restored with
  `yoi --local resume` and are not part of the Workspace Worker catalog.

Options:
      --backend <URL>      Use this Workspace Backend
      --workspace-id <ID>  Select a Backend Workspace explicitly; no Git checkout needed
      --workspace <PATH>   Match this Git repository against Server DB Repository records
  -r, --stopped            List stopped Backend Workers
      --runtime-id <ID>    Restrict the Backend Worker picker to a Runtime id
  -h, --help               Print help
"#;

fn print_workers_help() {
    println!("{WORKERS_HELP}");
}

const RESUME_HELP: &str = r#"yoi resume

Usage:
  yoi [TARGET] resume [--workspace <PATH>|--all] [--runtime-id <ID>]

Target options:
      --local              Restore from the client-owned Standalone Worker store
      --backend <URL>      Restore a stopped Backend Workspace Worker
      --workspace-id <ID>  Select a Backend Workspace explicitly; no Git checkout needed

Options:
      --workspace <PATH>   Scope Standalone Workers to this cwd identity (defaults to cwd)
      --all                Include Standalone Workers from every cwd identity
      --runtime-id <ID>    Restrict the Backend stopped-Worker picker to a Runtime id
  -h, --help               Print help
"#;

fn print_resume_help() {
    println!("{RESUME_HELP}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workdir_share_parses_explicit_backend_workspace_and_bounded_ttl() {
        let args = vec![
            "share".to_string(),
            "./session-log".to_string(),
            "--read-write".to_string(),
            "--ttl".to_string(),
            "90m".to_string(),
            "--display-name".to_string(),
            "session-analysis".to_string(),
            "--workspace-name".to_string(),
            "workspace-a".to_string(),
            "--non-interactive".to_string(),
        ];
        let target = TargetSelection {
            backend_url: Some("https://backend.example".to_string()),
            ..TargetSelection::default()
        };
        let Mode::WorkdirShare(options) = parse_workdir_args(&args, &target).unwrap() else {
            panic!("expected Workdir share mode");
        };
        assert_eq!(options.path, PathBuf::from("./session-log"));
        assert_eq!(options.workspace_name.as_deref(), Some("workspace-a"));
        assert_eq!(options.backend_url, "https://backend.example");
        assert_eq!(options.display_name, "session-analysis");
        assert_eq!(options.ttl, Some(Duration::from_secs(5_400)));
        assert_eq!(
            options.permissions,
            server_api::ExternalWorkdirPermissions {
                read: true,
                write: true,
                command: false,
            }
        );
        assert!(options.non_interactive);
    }

    #[test]
    fn workdir_share_parses_command_as_the_full_hierarchical_level() {
        let args = vec![
            "share".to_string(),
            ".".to_string(),
            "--config".to_string(),
            "host/client.toml".to_string(),
            "--permission".to_string(),
            "command".to_string(),
            "--workspace-name".to_string(),
            "workspace-a".to_string(),
            "--non-interactive".to_string(),
        ];
        let target = TargetSelection {
            backend_url: Some("https://backend.example".to_string()),
            ..TargetSelection::default()
        };
        let Mode::WorkdirShare(options) = parse_workdir_args(&args, &target).unwrap() else {
            panic!("expected Workdir share mode");
        };
        assert_eq!(
            options.client_config_path,
            Some(PathBuf::from("host/client.toml"))
        );
        assert_eq!(
            options.permissions,
            server_api::ExternalWorkdirPermissions::COMMAND
        );
    }

    #[test]
    fn workdir_share_explicit_client_config_resolves_its_backend() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("client.toml");
        fs::write(
            &path,
            "default_backend = 'sharing'\n[backends.sharing]\nurl = 'https://sharing.example'\n[workdir.command]\nisolation = 'unconfined'\n",
        )
        .unwrap();
        let args = vec![
            "share".to_string(),
            ".".to_string(),
            "--config".to_string(),
            path.to_str().unwrap().to_string(),
            "--permission".to_string(),
            "command".to_string(),
        ];
        let Mode::WorkdirShare(options) =
            parse_workdir_args(&args, &TargetSelection::default()).unwrap()
        else {
            panic!("expected Workdir share mode");
        };
        assert_eq!(options.backend_url, "https://sharing.example");
        assert_eq!(options.client_config_path.as_deref(), Some(path.as_path()));

        fs::remove_file(&path).unwrap();
        let error = parse_workdir_args(&args, &TargetSelection::default()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("explicit client config does not exist")
        );
    }

    #[test]
    fn workdir_share_accepts_all_selections_as_non_interactive_arguments() {
        for (level, permissions) in [
            ("read", server_api::ExternalWorkdirPermissions::READ),
            ("write", server_api::ExternalWorkdirPermissions::WRITE),
            ("command", server_api::ExternalWorkdirPermissions::COMMAND),
        ] {
            for (ttl, expected_ttl) in [
                ("none", None),
                ("unlimited", None),
                ("60s", Some(Duration::from_secs(60))),
                ("90m", Some(Duration::from_secs(5400))),
                ("24h", Some(Duration::from_secs(86400))),
            ] {
                let args = [
                    "share",
                    "./project",
                    "--backend",
                    "https://backend.example",
                    "--workspace-name",
                    "workspace-a",
                    "--permission",
                    level,
                    "--ttl",
                    ttl,
                    "--display-name",
                    "project",
                    "--non-interactive",
                ]
                .map(str::to_owned);
                let Mode::WorkdirShare(options) =
                    parse_workdir_args(&args, &TargetSelection::default()).unwrap()
                else {
                    panic!("expected Workdir share mode");
                };
                assert_eq!(options.path, PathBuf::from("./project"));
                assert_eq!(options.backend_url, "https://backend.example");
                assert_eq!(options.workspace_name.as_deref(), Some("workspace-a"));
                assert_eq!(options.display_name, "project");
                assert_eq!(options.permissions, permissions);
                assert_eq!(options.ttl, expected_ttl);
                assert!(options.non_interactive);
            }
        }
    }

    #[test]
    fn workdir_share_workspace_name_is_explicit_and_preserves_spaces_and_unicode() {
        let target = TargetSelection {
            backend_url: Some("https://backend.example".into()),
            ..Default::default()
        };
        let args = [
            "share",
            ".",
            "--workspace-name",
            "開発 Workspace",
            "--non-interactive",
        ]
        .map(str::to_owned);
        let Mode::WorkdirShare(options) = parse_workdir_args(&args, &target).unwrap() else {
            panic!("expected share");
        };
        assert_eq!(options.workspace_name.as_deref(), Some("開発 Workspace"));
        for args in [
            vec!["share", ".", "--workspace-name"],
            vec!["share", ".", "--workspace-name", "   "],
            vec![
                "share",
                ".",
                "--workspace-name",
                "Alpha",
                "--workspace-name",
                "Beta",
            ],
            vec!["share", ".", "--workspace-id", "1"],
            vec![
                "share",
                ".",
                "--workspace-name",
                "Alpha",
                "--workspace-id",
                "1",
            ],
        ] {
            assert!(
                parse_workdir_args(
                    &args.into_iter().map(str::to_owned).collect::<Vec<_>>(),
                    &target
                )
                .is_err()
            );
        }
        let global_id = TargetSelection {
            workspace_id: Some("1".into()),
            ..target
        };
        assert!(
            parse_workdir_args(&args, &global_id)
                .unwrap_err()
                .0
                .contains("uses --workspace-name")
        );
    }

    #[test]
    fn workdir_share_rejects_repeated_ttl_even_after_explicit_unlimited() {
        for first in ["none", "unlimited", "1h"] {
            let args = ["share", ".", "--ttl", first, "--ttl", "2h"].map(str::to_owned);
            assert!(
                parse_workdir_args(&args, &TargetSelection::default())
                    .unwrap_err()
                    .0
                    .contains("--ttl may only be provided once")
            );
        }
    }

    #[test]
    fn workdir_share_defaults_to_interactive_read_only_and_unlimited() {
        let args = vec!["share".to_string(), ".".to_string()];
        let target = TargetSelection {
            backend_url: Some("https://backend.example".to_string()),
            ..TargetSelection::default()
        };
        let Mode::WorkdirShare(options) = parse_workdir_args(&args, &target).unwrap() else {
            panic!("expected Workdir share mode");
        };
        assert_eq!(options.workspace_name, None);
        assert_eq!(options.display_name, "External Workdir");
        assert_eq!(options.ttl, None);
        assert_eq!(
            options.permissions,
            server_api::ExternalWorkdirPermissions::default()
        );
        assert!(!options.non_interactive);
    }

    #[test]
    fn workdir_share_rejects_invalid_or_conflicting_automation_options() {
        let target = TargetSelection {
            backend_url: Some("https://backend.example".to_string()),
            ..TargetSelection::default()
        };
        for args in [
            vec!["share", ".", "--config"],
            vec!["share", ".", "--config", ""],
            vec!["share", ".", "--config", "a", "--config", "b"],
        ] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert!(
                parse_workdir_args(&args, &target)
                    .unwrap_err()
                    .0
                    .contains("--config")
            );
        }
        let invalid_ttl = vec![
            "share".to_string(),
            ".".to_string(),
            "--ttl".to_string(),
            "25h".to_string(),
        ];
        assert!(
            parse_workdir_args(&invalid_ttl, &target)
                .unwrap_err()
                .0
                .contains("24h")
        );

        let conflict = vec![
            "share".to_string(),
            ".".to_string(),
            "--read-only".to_string(),
            "--read-write".to_string(),
        ];
        assert!(
            parse_workdir_args(&conflict, &target)
                .unwrap_err()
                .0
                .contains("conflicts")
        );

        let legacy_conflict = vec![
            "share".to_string(),
            ".".to_string(),
            "--read-write".to_string(),
            "--permission".to_string(),
            "command".to_string(),
        ];
        assert!(
            parse_workdir_args(&legacy_conflict, &target)
                .unwrap_err()
                .0
                .contains("conflicts")
        );

        let multiple_levels = vec![
            "share".to_string(),
            ".".to_string(),
            "--permission".to_string(),
            "write".to_string(),
            "--permission".to_string(),
            "command".to_string(),
        ];
        assert!(
            parse_workdir_args(&multiple_levels, &target)
                .unwrap_err()
                .0
                .contains("selects one level")
        );

        let missing_workspace = TargetSelection {
            backend_url: Some("https://backend.example".to_string()),
            ..TargetSelection::default()
        };
        let automation = vec![
            "share".to_string(),
            ".".to_string(),
            "--non-interactive".to_string(),
        ];
        assert!(
            parse_workdir_args(&automation, &missing_workspace)
                .unwrap_err()
                .0
                .contains("--workspace-name")
        );
    }

    #[test]
    fn cli_parses_connection_before_starting_tokio_runtime() {
        let mut parsed = false;

        let _ = start_cli(|| {
            assert!(
                tokio::runtime::Handle::try_current().is_err(),
                "connection resolution must run before the CLI Tokio runtime starts"
            );
            parsed = true;
            Ok(Mode::Help)
        });

        assert!(parsed);
    }
    use crate::cli_connection::CliConnectionInput;
    use client::{BackendTarget, StandaloneTarget, Target, TargetKind, WorkerListRequest};
    use std::process::Command;

    struct FixedCliConnectionResolver {
        backend_url: &'static str,
    }

    impl CliConnectionResolver for FixedCliConnectionResolver {
        fn resolve_connection(
            &self,
            _command: CliCommand,
            input: CliConnectionInput<'_>,
        ) -> Result<Box<dyn Target>, ParseError> {
            match input {
                CliConnectionInput::DefaultTarget { .. } | CliConnectionInput::StandaloneTarget => {
                    Ok(Box::new(StandaloneTarget::new(
                        "/tmp/yoi-test-standalone-state",
                    )))
                }
                CliConnectionInput::BackendTarget { workspace_id, .. } => Ok(Box::new(
                    BackendTarget::new(self.backend_url, workspace_id.map(str::to_string)),
                )),
            }
        }
    }

    struct DefaultBackendCliConnectionResolver {
        backend_url: &'static str,
    }

    impl CliConnectionResolver for DefaultBackendCliConnectionResolver {
        fn resolve_connection(
            &self,
            _command: CliCommand,
            input: CliConnectionInput<'_>,
        ) -> Result<Box<dyn Target>, ParseError> {
            let workspace_id = match input {
                CliConnectionInput::DefaultTarget { workspace_id }
                | CliConnectionInput::BackendTarget { workspace_id, .. } => workspace_id,
                CliConnectionInput::StandaloneTarget => {
                    return Ok(Box::new(StandaloneTarget::new(
                        "/tmp/yoi-test-standalone-state",
                    )));
                }
            };
            Ok(Box::new(BackendTarget::new(
                self.backend_url,
                workspace_id.map(str::to_string),
            )))
        }

        fn select_workspace_for_repository(
            &self,
            _explicit_backend_url: Option<&str>,
            _repository_path: &Path,
        ) -> Result<(String, String), ParseError> {
            Ok((
                self.backend_url.to_string(),
                "workspace-from-backend".to_string(),
            ))
        }
    }

    struct OfflineBackendCliConnectionResolver;

    impl CliConnectionResolver for OfflineBackendCliConnectionResolver {
        fn resolve_connection(
            &self,
            _command: CliCommand,
            _input: cli_connection::CliConnectionInput<'_>,
        ) -> Result<Box<dyn Target>, ParseError> {
            Ok(Box::new(BackendTarget::new(
                "http://offline.example",
                None::<String>,
            )))
        }

        fn select_workspace_for_repository(
            &self,
            _explicit_backend_url: Option<&str>,
            _repository_path: &Path,
        ) -> Result<(String, String), ParseError> {
            Err(ParseError(
                "failed to query Backend Workspace catalog: Backend is offline".to_string(),
            ))
        }
    }

    #[test]
    fn parser_never_uses_host_local_worker_catalog_without_backend_option() {
        let resolver = FixedCliConnectionResolver {
            backend_url: "http://fake-backend.example",
        };
        let args = vec!["workers".to_string()];
        let error = parse_args_slice_with_connection_resolver(&args, &resolver).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("requires a Backend connection target")
        );
    }

    #[test]
    fn client_config_default_connection_defaults_to_standalone() {
        let config = ClientConfigFile::default();
        assert_eq!(
            config.default_connection,
            ClientDefaultConnection::Standalone
        );
    }

    #[test]
    fn client_config_overlay_merges_property_wise() {
        let mut config = ClientConfigFile::default();
        config.apply_overlay(
            toml::from_str(
                r#"
default_backend = "global"
default_connection = "backend"

[backends.global]
url = "http://global.example"

[backends.shared]
url = "http://shared-global.example"

[workspaces.workspace-a]
backend = "global"

[workdir.command]
memory_max = 33554432
"#,
            )
            .unwrap(),
        );
        config.apply_overlay(
            toml::from_str(
                r#"
default_backend = "shared"

[backends.shared]
url = "http://shared-cwd.example"

[workspaces.workspace-b]
backend = "shared"
"#,
            )
            .unwrap(),
        );

        assert_eq!(config.default_connection, ClientDefaultConnection::Backend);
        assert_eq!(config.default_backend.as_deref(), Some("shared"));
        assert_eq!(
            config
                .backends
                .get("global")
                .and_then(|backend| backend.url.as_deref()),
            Some("http://global.example")
        );
        assert_eq!(
            config
                .backends
                .get("shared")
                .and_then(|backend| backend.url.as_deref()),
            Some("http://shared-cwd.example")
        );
        assert_eq!(
            config
                .workspaces
                .get("workspace-a")
                .and_then(|workspace| workspace.backend.as_deref()),
            Some("global")
        );
        assert_eq!(
            config
                .workspaces
                .get("workspace-b")
                .and_then(|workspace| workspace.backend.as_deref()),
            Some("shared")
        );
        assert_eq!(config.workdir.command.memory_max, Some(33554432));
        config.apply_overlay(
            toml::from_str("[workdir.command]\nisolation = 'unconfined'\n").unwrap(),
        );
        assert_eq!(
            config.workdir.command.isolation,
            manifest::host_config::CommandIsolation::Unconfined
        );
        assert_eq!(config.workdir.command.memory_max, None);
    }

    #[test]
    fn top_level_help_matches_current_target_surface() {
        assert!(TOP_LEVEL_HELP.contains("Target selection:"));
        assert!(TOP_LEVEL_HELP.contains("client config"));
        assert!(TOP_LEVEL_HELP.contains("default_connection = \"local\""));
        assert!(TOP_LEVEL_HELP.contains("yoi-server"));
        assert!(TOP_LEVEL_HELP.contains("yoi-runtime"));
        assert!(TOP_LEVEL_HELP.contains(
            "plugin <COMMAND>             Author packages or manage Backend Plugin catalog"
        ));
        assert!(!TOP_LEVEL_HELP.contains("Build/check/list/show plugins"));
        assert!(TOP_LEVEL_HELP.contains("yoi workspace create"));
        assert!(!TOP_LEVEL_HELP.contains("yoi workspace serve"));
        assert!(!TOP_LEVEL_HELP.contains("yoi server"));
        assert!(!TOP_LEVEL_HELP.contains("TARGET_OPTIONS"));
    }

    #[test]
    fn parse_login_preserves_top_level_backend_selector() {
        match parse_args_from(["--backend", "http://127.0.0.1:8787", "login", "--no-wait"]).unwrap()
        {
            Mode::Login {
                backend_url,
                no_wait,
            } => {
                assert_eq!(backend_url, "http://127.0.0.1:8787");
                assert!(no_wait);
            }
            other => panic!("expected Login mode, got {other:?}"),
        }
    }

    #[test]
    fn parse_login_rejects_repeated_backend_selectors_in_each_scope() {
        for args in [
            vec![
                "--backend",
                "http://127.0.0.1:8787",
                "--backend=http://127.0.0.1:8788",
                "login",
            ],
            vec![
                "login",
                "--backend",
                "http://127.0.0.1:8787",
                "--backend=http://127.0.0.1:8788",
            ],
        ] {
            let error = parse_args_from(args).unwrap_err().to_string();
            assert!(error.contains("must not be provided more than once"));
        }
    }

    #[test]
    fn parse_login_rejects_non_backend_or_duplicate_target_selectors() {
        assert!(
            parse_args_from(["--local", "login"])
                .unwrap_err()
                .to_string()
                .contains("cannot use --local")
        );
        assert!(
            parse_args_from([
                "--backend",
                "http://127.0.0.1:8787",
                "login",
                "--backend",
                "http://127.0.0.1:8788",
            ])
            .unwrap_err()
            .to_string()
            .contains("not both")
        );
    }

    #[test]
    fn parse_local_only_commands_reject_backend_target_options() {
        let err = parse_args_from(["keys", "--workspace-id=workspace-a"]).unwrap_err();
        assert_eq!(
            err.to_string(),
            "yoi keys uses a host-only connection target and cannot accept Backend target option `--workspace-id=workspace-a`"
        );
    }

    #[test]
    fn parse_backend_runtime_target_mode() {
        match parse_args_from([
            "--backend",
            "http://127.0.0.1:8787",
            "--workspace-id",
            "workspace-a",
            "--runtime-id",
            "runtime-a",
            "--worker-id",
            "worker-b",
        ])
        .unwrap()
        {
            Mode::Tui {
                target,
                mode:
                    LaunchMode::OpenWorker {
                        runtime_id,
                        worker_id,
                    },
                ..
            } => {
                assert_eq!(target.kind(), TargetKind::Backend);
                let connection = target
                    .connect_worker(client::WorkerConnectionSelector::new(
                        runtime_id.clone(),
                        worker_id.clone(),
                    ))
                    .unwrap();
                assert_eq!(connection.target.base_url, "http://127.0.0.1:8787");
                assert_eq!(runtime_id, "runtime-a");
                assert_eq!(worker_id, "worker-b");
            }
            _ => panic!("expected OpenWorker mode"),
        }
    }

    #[test]
    fn parse_standalone_rejects_backend_runtime_selectors() {
        let runtime_error = parse_args_from(["--local", "--runtime-id", "runtime-a"])
            .unwrap_err()
            .to_string();
        assert!(runtime_error.contains("Standalone does not accept Backend Runtime selectors"));

        let worker_error = parse_args_from([
            "--local",
            "--runtime-id",
            "runtime-a",
            "--worker-id",
            "worker-b",
        ])
        .unwrap_err()
        .to_string();
        assert!(worker_error.contains("Standalone does not accept Backend Runtime selectors"));
    }

    #[test]
    fn parse_backend_runtime_target_requires_runtime_for_worker_identity() {
        let err = parse_args_from(["--backend", "http://127.0.0.1:8787", "--worker-id", "w"])
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "--worker-id requires --runtime-id for Runtime API attach"
        );
    }

    #[test]
    fn parse_backend_runtime_picker_target_mode() {
        match parse_args_from([
            "--backend",
            "http://127.0.0.1:8787",
            "--workspace-id",
            "workspace-a",
            "--runtime-id",
            "r",
        ])
        .unwrap()
        {
            Mode::Tui {
                target,
                mode: LaunchMode::Workers { runtime_id, .. },
                ..
            } => {
                assert_eq!(target.kind(), TargetKind::Backend);
                let workers = target
                    .list_workers(WorkerListRequest::new(runtime_id.clone()))
                    .unwrap();
                assert_eq!(workers.backend_target.base_url, "http://127.0.0.1:8787");
                assert_eq!(workers.backend_target.runtime_id.as_deref(), Some("r"));
                assert_eq!(runtime_id.as_deref(), Some("r"));
            }
            _ => panic!("expected Workers mode"),
        }
    }

    #[test]
    fn parse_default_backend_creates_a_worker_before_attach() {
        let resolver = DefaultBackendCliConnectionResolver {
            backend_url: "http://default-backend.example",
        };

        match parse_args_slice_with_connection_resolver(&[], &resolver).unwrap() {
            Mode::Tui {
                target,
                mode: LaunchMode::BackendSpawn,
                ..
            } => assert_eq!(target.kind(), TargetKind::Backend),
            other => panic!("expected BackendSpawn mode, got {other:?}"),
        }
    }

    #[test]
    fn parse_bare_backend_creates_a_worker_before_attach() {
        match parse_args_from([
            "--backend",
            "http://127.0.0.1:8787",
            "--workspace-id",
            "workspace-a",
        ])
        .unwrap()
        {
            Mode::Tui {
                target,
                mode: LaunchMode::BackendSpawn,
                ..
            } => {
                assert_eq!(target.kind(), TargetKind::Backend);
                let launch = target.launch_backend_worker().unwrap();
                assert_eq!(launch.target.base_url, "http://127.0.0.1:8787");
                assert_eq!(launch.target.workspace_id.as_deref(), Some("workspace-a"));
            }
            other => panic!("expected BackendSpawn mode, got {other:?}"),
        }
    }

    #[test]
    fn parse_workers_subcommand_uses_backend_runtime_picker() {
        match parse_args_from([
            "--backend",
            "http://127.0.0.1:8787",
            "--workspace-id",
            "workspace-a",
            "workers",
        ])
        .unwrap()
        {
            Mode::Tui {
                target,
                mode: LaunchMode::Workers { runtime_id, .. },
                ..
            } => {
                assert_eq!(target.kind(), TargetKind::Backend);
                let workers = target
                    .list_workers(WorkerListRequest::new(runtime_id.clone()))
                    .unwrap();
                assert_eq!(workers.backend_target.base_url, "http://127.0.0.1:8787");
                assert_eq!(
                    workers.backend_target.workspace_id.as_deref(),
                    Some("workspace-a")
                );
                assert_eq!(runtime_id, None);
            }
            _ => panic!("expected Workers mode"),
        }
    }

    #[test]
    fn parser_explicit_local_overrides_default_backend_with_standalone_target() {
        let resolver = DefaultBackendCliConnectionResolver {
            backend_url: "http://default-backend.example",
        };
        let args = ["--local", "--worker", "my-local-worker"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>();
        let mode = parse_args_slice_with_connection_resolver(&args, &resolver).unwrap();
        let Mode::Tui { target, mode, .. } = mode else {
            panic!("expected TUI mode")
        };

        assert_eq!(target.kind(), TargetKind::Standalone);
        assert!(matches!(
            mode,
            LaunchMode::Spawn {
                worker_name: Some(ref name),
                profile: None,
                subject_id: None,
            } if name == "my-local-worker"
        ));
        assert!(target.spawn_worker().unwrap().state_dir.is_absolute());
    }

    #[test]
    fn subject_selection_is_carried_only_to_local_fresh_spawn() {
        let resolver = DefaultBackendCliConnectionResolver {
            backend_url: "http://default-backend.example",
        };
        for selector in [
            vec!["--subject", "subject-id"],
            vec!["--subject=subject-id"],
        ] {
            let args = [
                vec!["--local", "--profile", "builtin:standalone-subjektiv"],
                selector,
            ]
            .concat()
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>();
            let Mode::Tui {
                target,
                mode: LaunchMode::Spawn { subject_id, .. },
                ..
            } = parse_args_slice_with_connection_resolver(&args, &resolver).unwrap()
            else {
                panic!("expected local spawn");
            };
            assert_eq!(target.kind(), TargetKind::Standalone);
            assert_eq!(subject_id.as_deref(), Some("subject-id"));
        }
        for input in [
            vec!["--subject", "subject-id"],
            vec![
                "--backend",
                "http://backend.example",
                "--subject",
                "subject-id",
            ],
            vec!["--local", "--workspace-id", "ws", "--subject=id"],
            vec!["--local", "--subject", ""],
            vec!["--local", "--subject", " "],
            vec!["--local", "--subject="],
            vec!["--local", "--subject=id", "--subject=other"],
            vec!["--local", "--subject=id", "--subject", "other"],
            vec!["--local", "--subject=id", "--session", "session"],
            vec![
                "--local",
                "--subject=id",
                "--socket",
                "socket",
                "--worker",
                "worker",
            ],
            vec!["--local", "--subject=id", "--runtime-id", "runtime"],
            vec!["--local", "--subject=id", "--worker-id", "worker"],
            vec!["--local", "resume", "--subject=id"],
            vec!["--local", "resume", "--subject", "id"],
        ] {
            let args = input
                .iter()
                .map(|arg| (*arg).to_owned())
                .collect::<Vec<_>>();
            assert!(
                parse_args_slice_with_connection_resolver(&args, &resolver).is_err(),
                "{input:?}"
            );
        }
    }

    #[test]
    fn subject_commands_require_explicit_local_target() {
        let resolver = DefaultBackendCliConnectionResolver {
            backend_url: "http://default-backend.example",
        };
        for command in [vec!["create", "assistant"], vec!["list"], vec!["--help"]] {
            let args = [vec!["--local", "subject"], command]
                .concat()
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>();
            let Mode::Subject { target, .. } =
                parse_args_slice_with_connection_resolver(&args, &resolver).unwrap()
            else {
                panic!("expected Subject mode");
            };
            assert_eq!(target.kind(), TargetKind::Standalone);
            assert!(target.spawn_worker().unwrap().state_dir.is_absolute());
        }
        for input in [
            vec!["subject", "list"],
            vec!["--backend", "http://backend.example", "subject", "list"],
            vec!["--local", "--workspace-id=ws", "subject", "list"],
            vec!["--local", "subject", "list", "--backend=url"],
        ] {
            let args = input
                .iter()
                .map(|arg| (*arg).to_owned())
                .collect::<Vec<_>>();
            assert!(
                parse_args_slice_with_connection_resolver(&args, &resolver).is_err(),
                "{input:?}"
            );
        }
    }

    #[test]
    fn parser_rejects_removed_top_level_resume_flags() {
        for (args, expected) in [
            (vec!["--resume"], "unknown argument: --resume"),
            (vec!["--local", "--resume"], "unknown argument: --resume"),
            (vec!["--all"], "unknown argument: --all"),
        ] {
            assert_eq!(parse_args_from(args).unwrap_err().to_string(), expected);
        }
    }

    #[test]
    fn parser_rejects_standalone_and_backend_target_together() {
        let err = parse_args_from(["--local", "--backend", "http://backend.example"]).unwrap_err();
        assert_eq!(
            err.to_string(),
            "--local and --backend are mutually exclusive"
        );
    }

    #[test]
    fn console_rejects_removed_session_and_socket_options() {
        for prefix in [vec!["--local"], vec!["--backend", "http://backend.example"]] {
            for option in [
                "--session",
                "--session=log",
                "--socket",
                "--socket=endpoint",
            ] {
                let args = [prefix.clone(), vec![option]].concat();
                let error = parse_args_from(args).unwrap_err();
                assert_eq!(error.to_string(), format!("unknown argument: {option}"));
            }
        }
    }

    #[test]
    fn backend_runtime_target_rejects_local_launch_options() {
        let err = parse_args_from([
            "--backend",
            "http://127.0.0.1:8787",
            "--runtime-id",
            "r",
            "--worker-id",
            "w",
            "--worker",
            "agent",
        ])
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Runtime API target cannot be combined with --worker or --profile"
        );
    }

    #[test]
    fn parse_bare_word_is_unknown_command() {
        let err = parse_args_from(["agent"]).unwrap_err();
        assert_eq!(err.to_string(), "unknown command `agent`");
    }

    #[test]
    fn removed_memory_command_is_unknown_without_touching_legacy_trees() {
        let temp = tempfile::tempdir().unwrap();
        let legacy = temp.path().join(".yoi/memory");
        std::fs::create_dir_all(&legacy).unwrap();
        let malformed = legacy.join("summary.md");
        std::fs::write(&malformed, "not: [valid").unwrap();

        let workspace = temp.path().to_string_lossy().into_owned();
        for args in [
            vec!["memory"],
            vec!["memory", "lint"],
            vec!["memory", "lint", "--help"],
            vec!["memory", "lint", "--workspace", workspace.as_str()],
        ] {
            let err = parse_args_from(args).unwrap_err();
            assert_eq!(err.to_string(), "unknown command `memory`");
        }
        assert_eq!(std::fs::read_to_string(malformed).unwrap(), "not: [valid");
        assert_eq!(std::fs::read_dir(&legacy).unwrap().count(), 1);

        let production = include_str!("main.rs")
            .split_once("#[cfg(test)]\nmod tests")
            .map(|(production, _)| production)
            .expect("CLI test module marker");
        for forbidden in ["MemoryLint", "memory_lint", ".yoi/memory"] {
            assert!(
                !production.contains(forbidden),
                "repository-local Memory CLI returned through {forbidden}"
            );
        }
    }

    #[test]
    fn parse_backend_resume_uses_restore_picker_intent() {
        match parse_args_from([
            "--backend",
            "http://127.0.0.1:8787",
            "--workspace-id",
            "workspace-a",
            "resume",
            "--runtime-id",
            "arcadia",
        ])
        .unwrap()
        {
            Mode::Tui {
                mode:
                    LaunchMode::Workers {
                        runtime_id,
                        intent: BackendWorkerPickerIntent::Resume,
                    },
                ..
            } => assert_eq!(runtime_id.as_deref(), Some("arcadia")),
            other => panic!("expected Backend resume picker, got {other:?}"),
        }
    }

    #[test]
    fn parse_workers_stopped_keeps_retained_attach_intent() {
        match parse_args_from([
            "--backend",
            "http://127.0.0.1:8787",
            "--workspace-id",
            "workspace-a",
            "workers",
            "--stopped",
            "--runtime-id",
            "arcadia",
        ])
        .unwrap()
        {
            Mode::Tui {
                mode:
                    LaunchMode::Workers {
                        runtime_id,
                        intent: BackendWorkerPickerIntent::Attach { include_stopped },
                    },
                ..
            } => {
                assert_eq!(runtime_id.as_deref(), Some("arcadia"));
                assert!(include_stopped);
            }
            other => panic!("expected retained Backend worker picker, got {other:?}"),
        }
    }

    #[test]
    fn parse_resume_subcommand_uses_standalone_store_by_default() {
        match parse_args_from(["resume"]).unwrap() {
            Mode::Tui {
                target,
                mode: LaunchMode::StandaloneResume { include_all },
                ..
            } => {
                assert_eq!(target.kind(), TargetKind::Standalone);
                assert!(!include_all);
            }
            other => panic!("expected StandaloneResume mode, got {other:?}"),
        }
    }

    #[test]
    fn parse_resume_preserves_standalone_cwd_scope() {
        match parse_args_from(["resume", "--workspace", "/tmp/resume-workspace"]).unwrap() {
            Mode::Tui {
                mode: LaunchMode::StandaloneResume { include_all },
                workspace_root,
                ..
            } => {
                assert!(!include_all);
                assert_eq!(workspace_root, PathBuf::from("/tmp/resume-workspace"));
            }
            other => panic!("expected StandaloneResume mode, got {other:?}"),
        }
    }

    #[test]
    fn parse_resume_all_expands_only_standalone_store_scope() {
        match parse_args_from(["resume", "--all"]).unwrap() {
            Mode::Tui {
                mode: LaunchMode::StandaloneResume { include_all },
                ..
            } => assert!(include_all),
            other => panic!("expected StandaloneResume mode, got {other:?}"),
        }
    }

    #[test]
    fn direct_worker_execution_is_rejected_without_compatibility_fallback() {
        for args in [
            vec!["worker"],
            vec!["worker", "--worker", "agent", "--profile", "default"],
        ] {
            let error = parse_args_from(args).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("direct Worker execution was removed")
            );
            assert!(error.to_string().contains("yoi --local serve --socket"));
        }
    }

    #[test]
    fn socket_commands_require_explicit_local_and_reject_backend_selection() {
        let resolver = DefaultBackendCliConnectionResolver {
            backend_url: "http://backend.example",
        };
        for command in ["serve", "attach"] {
            for args in [
                vec![command, "--socket", "/tmp/host.sock"],
                vec![
                    "--backend=http://backend.example",
                    command,
                    "--socket=/tmp/host.sock",
                ],
                vec![
                    "--local",
                    "--workspace-id=workspace",
                    command,
                    "--socket=/tmp/host.sock",
                ],
            ] {
                let input = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
                assert!(
                    parse_args_slice_with_connection_resolver(&input, &resolver).is_err(),
                    "{input:?}"
                );
            }
        }
    }

    #[test]
    fn socket_commands_dispatch_without_backend_default_or_workspace_discovery() {
        let resolver = DefaultBackendCliConnectionResolver {
            backend_url: "http://backend.example",
        };
        let args = [
            "--local",
            "serve",
            "--socket=/tmp/host.sock",
            "--profile=builtin:standalone",
        ]
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>();
        let Mode::LocalServe { options, state_dir } =
            parse_args_slice_with_connection_resolver(&args, &resolver).unwrap()
        else {
            panic!("expected headless serve")
        };
        assert_eq!(options.profile.as_deref(), Some("builtin:standalone"));
        assert!(state_dir.is_absolute());

        let args = ["--local", "attach", "--socket=/tmp/host.sock"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>();
        let Mode::LocalAttach(endpoint) =
            parse_args_slice_with_connection_resolver(&args, &resolver).unwrap()
        else {
            panic!("expected attach")
        };
        assert_eq!(endpoint, PathBuf::from("/tmp/host.sock"));
    }

    #[test]
    fn socket_attach_and_help_do_not_require_worker_state_resolution() {
        struct UnavailableWorkerState;
        impl CliConnectionResolver for UnavailableWorkerState {
            fn resolve_connection(
                &self,
                _command: CliCommand,
                _input: CliConnectionInput<'_>,
            ) -> Result<Box<dyn Target>, ParseError> {
                Err(ParseError(
                    "Standalone state directory is unavailable".to_owned(),
                ))
            }
        }
        let resolver = UnavailableWorkerState;
        for command in ["serve", "attach"] {
            let args = ["--local", command, "--help"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>();
            assert!(matches!(
                parse_args_slice_with_connection_resolver(&args, &resolver).unwrap(),
                Mode::LocalHelp(_)
            ));
        }
        let args = ["--local", "attach", "--socket=/tmp/host.sock"]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>();
        assert!(matches!(
            parse_args_slice_with_connection_resolver(&args, &resolver).unwrap(),
            Mode::LocalAttach(_)
        ));
        assert!(TOP_LEVEL_HELP.contains("--local serve --socket <PATH>"));
        assert!(TOP_LEVEL_HELP.contains("--local attach --socket <PATH>"));
    }

    #[test]
    fn parse_worker_delete_uses_cleanup_mode() {
        match parse_args_from(["worker", "delete", "agent", "--dry-run"]).unwrap() {
            Mode::WorkerCleanup(worker_cleanup_cli::WorkerCleanupCli::Delete(options)) => {
                assert_eq!(options.name, "agent");
                assert!(options.dry_run);
                assert!(!options.force);
            }
            _ => panic!("expected Worker cleanup delete mode"),
        }
    }

    #[test]
    fn parse_worker_prune_uses_cleanup_mode() {
        match parse_args_from(["worker", "prune", "--older-than", "30d"]).unwrap() {
            Mode::WorkerCleanup(worker_cleanup_cli::WorkerCleanupCli::Prune(options)) => {
                assert_eq!(
                    options.older_than,
                    std::time::Duration::from_secs(30 * 24 * 60 * 60)
                );
            }
            _ => panic!("expected Worker cleanup prune mode"),
        }
    }

    #[test]
    fn explicit_standalone_ignores_malformed_repository_workspace_identity() {
        let repository = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repository.path().join(".yoi")).unwrap();
        std::fs::write(
            repository.path().join(".yoi/workspace.toml"),
            "this is not valid toml = [",
        )
        .unwrap();
        let resolver = FixedCliConnectionResolver {
            backend_url: "http://fake-backend.example",
        };

        let target = resolve_tui_target(
            &resolver,
            CliCommand::DefaultTui,
            &TargetSelection {
                explicit_local: true,
                ..TargetSelection::default()
            },
            repository.path(),
        )
        .unwrap();

        assert_eq!(target.kind(), TargetKind::Standalone);
    }

    #[test]
    fn default_standalone_ignores_malformed_repository_workspace_identity() {
        let repository = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(repository.path().join(".yoi")).unwrap();
        std::fs::write(
            repository.path().join(".yoi/workspace.toml"),
            "this is not valid toml = [",
        )
        .unwrap();
        let resolver = FixedCliConnectionResolver {
            backend_url: "http://fake-backend.example",
        };

        let target = resolve_tui_target(
            &resolver,
            CliCommand::DefaultTui,
            &TargetSelection::default(),
            repository.path(),
        )
        .unwrap();

        assert_eq!(target.kind(), TargetKind::Standalone);
    }

    #[test]
    fn client_config_reader_uses_only_the_supplied_global_path() {
        let root = tempfile::tempdir().unwrap();
        let global = root.path().join("client/config.toml");
        std::fs::create_dir_all(global.parent().unwrap()).unwrap();
        std::fs::write(
            &global,
            "default_backend = \"main\"\ndefault_connection = \"local\"\n[backends.main]\nurl = \"http://backend.example\"\n[workspaces.workspace-a]\nbackend = \"main\"\n[workdir.command]\nmemory_max = 33554432\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.path().join("repository/.yoi")).unwrap();
        std::fs::write(
            root.path().join("repository/.yoi/client.config.toml"),
            "this is not valid toml = [",
        )
        .unwrap();

        let config = read_client_config_from_global_path(Some(&global))
            .unwrap()
            .unwrap();

        assert_eq!(
            config.default_connection,
            ClientDefaultConnection::Standalone
        );
        assert_eq!(
            config.backends["main"].url.as_deref(),
            Some("http://backend.example")
        );
        assert_eq!(config.default_backend.as_deref(), Some("main"));
        assert_eq!(
            config.workspaces["workspace-a"].backend.as_deref(),
            Some("main")
        );
        assert_eq!(
            config.workdir.command.isolation,
            manifest::host_config::CommandIsolation::Systemd
        );
        assert_eq!(config.workdir.command.memory_max, Some(33554432));
    }

    #[test]
    fn workdir_share_explicit_client_config_overrides_global_without_fallback() {
        let root = tempfile::tempdir().unwrap();
        let global = root.path().join("client.toml");
        let explicit = root.path().join("share-client.toml");
        fs::write(&global, "[workdir.command]\nmemory_max = 33554432\n").unwrap();
        fs::write(&explicit, "[workdir.command]\nisolation = 'unconfined'\n").unwrap();

        let config = read_workdir_share_config(Some(&explicit), Some(&global)).unwrap();
        assert_eq!(
            config.workdir.command.isolation,
            manifest::host_config::CommandIsolation::Unconfined
        );
        assert_eq!(config.workdir.command.memory_max, None);
        let config = read_workdir_share_config(None, Some(&global)).unwrap();
        assert_eq!(config.workdir.command.memory_max, Some(33554432));

        fs::remove_file(&explicit).unwrap();
        let error = read_workdir_share_config(Some(&explicit), Some(&global)).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("explicit client config does not exist")
        );
        fs::write(
            &explicit,
            "[workdir.command]\nisolation = 'private-value'\n",
        )
        .unwrap();
        assert!(read_workdir_share_config(Some(&explicit), Some(&global)).is_err());

        fs::write(&global, "this is invalid TOML = [").unwrap();
        fs::write(&explicit, "[workdir.command]\nisolation = 'unconfined'\n").unwrap();
        assert!(read_workdir_share_config(Some(&explicit), Some(&global)).is_ok());
    }

    #[test]
    fn absent_client_command_policy_stays_protected_and_ignores_server_settings() {
        let root = tempfile::tempdir().unwrap();
        let global = root.path().join("client.toml");
        fs::write(
            root.path().join("server.toml"),
            "[workdir.command]\nisolation = 'unconfined'\n",
        )
        .unwrap();

        for raw in [
            None,
            Some("default_connection = 'backend'\n"),
            Some("[workdir]\n"),
        ] {
            if let Some(raw) = raw {
                fs::write(&global, raw).unwrap();
            }
            for global_path in [None, Some(global.as_path())] {
                let config = read_workdir_share_config(None, global_path).unwrap();
                assert_eq!(
                    config.workdir.command.isolation,
                    manifest::host_config::CommandIsolation::Systemd
                );
                assert_eq!(config.workdir.command.memory_max, None);
            }
        }
    }

    #[test]
    fn client_command_policy_rejects_invalid_explicit_limits_and_typed_input() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("client.toml");
        for fields in [
            "memory_max = 0",
            "parallel = 1",
            "isolation = 'private-value'",
            "private_key = 'private-value'",
        ] {
            fs::write(&path, format!("[workdir.command]\n{fields}\n")).unwrap();
            let error = read_client_config_from_global_path(Some(&path)).unwrap_err();
            assert!(!error.to_string().contains("private-value"));
        }
    }

    #[test]
    fn client_config_read_errors_are_not_absence_or_value_disclosure() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("client.toml");
        assert!(
            read_client_config_from_global_path(Some(&path))
                .unwrap()
                .is_none()
        );
        assert!(read_client_config_from_global_path(Some(root.path())).is_err());
        for bytes in [
            b"default_backend = 'private-value'\ninvalid = [".to_vec(),
            vec![0xff],
            vec![b' '; 64 * 1024 + 1],
        ] {
            fs::write(&path, bytes).unwrap();
            let error = read_client_config_from_global_path(Some(&path)).unwrap_err();
            assert!(!error.to_string().contains("private-value"));
        }
    }

    #[test]
    fn backend_workspace_selection_reports_offline_without_local_fallback() {
        let workspace = tempfile::tempdir().unwrap();
        fs::create_dir_all(workspace.path().join(".yoi")).unwrap();
        fs::write(
            workspace.path().join(".yoi/workspace.toml"),
            "workspace_id = \"stale-local-workspace\"\n",
        )
        .unwrap();

        let error = resolve_tui_target(
            &OfflineBackendCliConnectionResolver,
            CliCommand::Ticket,
            &TargetSelection::default(),
            workspace.path(),
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("Backend is offline"));
        assert!(!error.contains("stale-local-workspace"));
    }

    #[test]
    fn workspace_create_parsing_requires_no_repository_inputs() {
        let resolver = FixedCliConnectionResolver {
            backend_url: "http://unused.example",
        };
        let args = [
            "--backend",
            "http://backend.example",
            "workspace",
            "create",
            "--display-name",
            "Research",
        ]
        .map(String::from);
        let Mode::WorkspaceCreate(options) =
            parse_args_slice_with_connection_resolver(&args, &resolver).unwrap()
        else {
            panic!("expected workspace creation mode");
        };
        assert_eq!(options.backend_url, "http://backend.example");
        assert_eq!(options.display_name, "Research");
        assert!(options.repository.is_none());
    }

    #[test]
    fn workspace_create_rejects_repository_options_and_invalid_creation_selectors() {
        let resolver = FixedCliConnectionResolver {
            backend_url: "http://unused.example",
        };
        for (prefix, suffix, expected) in [
            (
                vec!["--local"],
                vec!["--display-name", "Research"],
                "cannot use --local",
            ),
            (
                vec!["--workspace-id", "existing"],
                vec!["--display-name", "Research"],
                "does not accept --workspace-id",
            ),
            (vec![], vec![], "requires --display-name NAME"),
            (
                vec![],
                vec!["--display-name"],
                "--display-name requires a value",
            ),
            (
                vec![],
                vec!["--display-name", "A", "--display-name", "B"],
                "may only be provided once",
            ),
            (
                vec![],
                vec!["--display-name", "A", "--repository", "/tmp"],
                "unknown yoi workspace create option `--repository`",
            ),
            (
                vec![],
                vec!["--display-name", "A", "--repository-key", "main"],
                "unknown yoi workspace create option `--repository-key`",
            ),
            (
                vec![],
                vec!["--display-name", "A", "--default-ref", "main"],
                "unknown yoi workspace create option `--default-ref`",
            ),
        ] {
            let args = [prefix, vec!["workspace", "create"], suffix]
                .concat()
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>();
            let error = parse_args_slice_with_connection_resolver(&args, &resolver).unwrap_err();
            assert!(error.to_string().contains(expected), "{args:?}: {error}");
        }
    }

    #[test]
    fn workspace_help_documents_repo_free_creation_without_resolving_backend() {
        for args in [
            vec!["workspace"],
            vec!["workspace", "--help"],
            vec!["workspace", "create", "--help"],
        ] {
            assert!(matches!(
                parse_args_from(args).unwrap(),
                Mode::WorkspaceHelp
            ));
        }
        assert!(TOP_LEVEL_HELP.contains("workspace create --display-name <NAME>"));
        assert!(WORKSPACE_HELP.contains("without an initial repository"));
        assert!(WORKSPACE_HELP.contains("--workspace-id <ID>"));
    }

    #[test]
    fn explicit_workspace_selects_backend_from_non_git_directory_even_with_local_default() {
        let directory = tempfile::tempdir().unwrap();
        let resolver = FixedCliConnectionResolver {
            backend_url: "http://configured-backend.example",
        };
        // This resolver defaults to Standalone and rejects repository-based selection.
        for command in [None, Some("workers"), Some("resume"), Some("panel")] {
            let mut args = vec!["--workspace-id".to_string(), "repo-free".to_string()];
            if let Some(command) = command {
                args.push(command.to_string());
            }
            args.extend([
                "--workspace".to_string(),
                directory.path().display().to_string(),
            ]);
            let Mode::Tui {
                target,
                mode,
                workspace_root,
            } = parse_args_slice_with_connection_resolver(&args, &resolver).unwrap()
            else {
                panic!("expected TUI mode for {args:?}");
            };
            assert_eq!(workspace_root, directory.path());
            assert_eq!(
                target.resolve().unwrap(),
                client::ResolvedTarget::Backend {
                    base_url: "http://configured-backend.example".to_string(),
                    workspace_id: "repo-free".to_string(),
                }
            );
            match command {
                None => assert!(matches!(mode, LaunchMode::BackendSpawn)),
                Some("workers") => assert!(matches!(
                    mode,
                    LaunchMode::Workers {
                        intent: BackendWorkerPickerIntent::Attach { .. },
                        ..
                    }
                )),
                Some("resume") => assert!(matches!(
                    mode,
                    LaunchMode::Workers {
                        intent: BackendWorkerPickerIntent::Resume,
                        ..
                    }
                )),
                Some("panel") => assert!(matches!(mode, LaunchMode::Panel)),
                _ => unreachable!(),
            }
        }
        assert!(!directory.path().join(".git").exists());
        assert!(!directory.path().join(".yoi").exists());
    }

    #[test]
    fn explicit_workspace_attaches_to_backend_worker_without_git_discovery() {
        let directory = tempfile::tempdir().unwrap();
        let resolver = FixedCliConnectionResolver {
            backend_url: "http://configured-backend.example",
        };
        let args = [
            vec![
                "--workspace-id=repo-free",
                "--runtime-id",
                "runtime-a",
                "--worker-id",
                "worker-a",
                "--workspace",
            ]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>(),
            vec![directory.path().display().to_string()],
        ]
        .concat();
        let Mode::Tui {
            target,
            mode:
                LaunchMode::OpenWorker {
                    runtime_id,
                    worker_id,
                },
            ..
        } = parse_args_slice_with_connection_resolver(&args, &resolver).unwrap()
        else {
            panic!("expected Backend Worker attach mode");
        };
        assert_eq!(
            target.resolve().unwrap(),
            client::ResolvedTarget::Backend {
                base_url: "http://configured-backend.example".to_string(),
                workspace_id: "repo-free".to_string(),
            }
        );
        assert_eq!(runtime_id, "runtime-a");
        assert_eq!(worker_id, "worker-a");
    }

    #[test]
    fn explicit_workspace_conflicts_with_local_selection() {
        let resolver = FixedCliConnectionResolver {
            backend_url: "http://unused.example",
        };
        let args = ["--local", "--workspace-id", "repo-free"].map(String::from);
        let error = parse_args_slice_with_connection_resolver(&args, &resolver).unwrap_err();
        assert_eq!(
            error.to_string(),
            "--local and --workspace-id are mutually exclusive"
        );
    }

    #[test]
    fn init_rejects_non_git_repository_instead_of_creating_repo_free_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let args = vec![
            "--display-name".to_string(),
            "Research".to_string(),
            "--repository-key".to_string(),
            "main".to_string(),
            "--repository".to_string(),
            directory.path().display().to_string(),
        ];
        let error = parse_init_args(&args, Some("http://backend.example".to_string())).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("not inside a readable Git repository")
        );
    }

    #[test]
    fn init_parsing_uses_git_root_without_writing_repository_local_identity() {
        let repository = tempfile::tempdir().unwrap();
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(repository.path())
            .status()
            .unwrap();
        let resolver = FixedCliConnectionResolver {
            backend_url: "http://unused.example",
        };
        let args = vec![
            "--backend".to_string(),
            "http://backend.example".to_string(),
            "init".to_string(),
            "--display-name".to_string(),
            "Workspace A".to_string(),
            "--repository-key".to_string(),
            "platform".to_string(),
            "--repository".to_string(),
            repository.path().display().to_string(),
            "--default-ref".to_string(),
            "develop".to_string(),
        ];

        let mode = parse_args_slice_with_connection_resolver(&args, &resolver).unwrap();

        let Mode::Init(options) = mode else {
            panic!("expected init mode");
        };
        assert_eq!(options.backend_url, "http://backend.example");
        assert_eq!(options.display_name, "Workspace A");
        assert_eq!(options.repository_key, "platform");
        assert_eq!(options.default_ref.as_deref(), Some("develop"));
        assert_eq!(
            options.repository_root,
            fs::canonicalize(repository.path()).unwrap()
        );
        assert!(!repository.path().join(".yoi/workspace.toml").exists());
    }

    #[test]
    fn init_parsing_rejects_an_omitted_repository_key() {
        let repository = tempfile::tempdir().unwrap();
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(repository.path())
            .status()
            .unwrap();
        let resolver = FixedCliConnectionResolver {
            backend_url: "http://unused.example",
        };
        let args = vec![
            "--backend".to_string(),
            "http://backend.example".to_string(),
            "init".to_string(),
            "--display-name".to_string(),
            "Workspace A".to_string(),
            "--repository".to_string(),
            repository.path().display().to_string(),
        ];

        let error = parse_args_slice_with_connection_resolver(&args, &resolver)
            .unwrap_err()
            .to_string();

        assert_eq!(error, "yoi init requires --repository-key KEY");
        assert!(!repository.path().join(".yoi/workspace.toml").exists());
    }

    #[test]
    fn default_backend_target_selects_workspace_from_backend_not_repository_file() {
        let workspace = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(workspace.path().join(".yoi")).unwrap();
        std::fs::write(
            workspace.path().join(".yoi/workspace.toml"),
            "workspace_id = \"workspace-from-root\"\n",
        )
        .unwrap();
        let resolver = DefaultBackendCliConnectionResolver {
            backend_url: "http://default-backend.example",
        };

        let target = resolve_tui_target(
            &resolver,
            CliCommand::Ticket,
            &TargetSelection::default(),
            workspace.path(),
        )
        .unwrap();

        assert_eq!(target.kind(), TargetKind::Backend);
        assert_eq!(
            target.resolve().unwrap(),
            client::ResolvedTarget::Backend {
                base_url: "http://default-backend.example".to_string(),
                workspace_id: "workspace-from-backend".to_string(),
            }
        );
    }

    #[test]
    fn parse_ticket_subcommand_uses_ticket_mode() {
        match parse_args_from(["ticket", "doctor"]).unwrap() {
            Mode::Ticket {
                cli: ticket_cli::TicketCli::Command(ticket_cli::TicketCommand::Doctor),
                target: client::ResolvedTarget::Standalone,
            } => {}
            _ => panic!("expected Ticket doctor mode"),
        }
    }

    #[test]
    fn parse_backend_ticket_keeps_resolved_workspace_target() {
        let resolver = FixedCliConnectionResolver {
            backend_url: "http://fake-backend.example",
        };
        let args = vec![
            "--backend".to_string(),
            "http://ignored-by-fixed-resolver.example".to_string(),
            "--workspace-id".to_string(),
            "workspace-a".to_string(),
            "ticket".to_string(),
            "doctor".to_string(),
        ];

        match parse_args_slice_with_connection_resolver(&args, &resolver).unwrap() {
            Mode::Ticket {
                cli: ticket_cli::TicketCli::Command(ticket_cli::TicketCommand::Doctor),
                target:
                    client::ResolvedTarget::Backend {
                        base_url,
                        workspace_id,
                    },
            } => {
                assert_eq!(base_url, "http://fake-backend.example");
                assert_eq!(workspace_id, "workspace-a");
            }
            other => panic!("expected Backend Ticket mode, got {other:?}"),
        }
    }

    #[test]
    fn parse_session_analyze_uses_session_mode() {
        match parse_args_from(["session", "analyze", "/tmp/session.jsonl", "--json"]).unwrap() {
            Mode::Session(session_cli::SessionCli::Analyze(options)) => {
                assert_eq!(options.path, PathBuf::from("/tmp/session.jsonl"));
                assert!(options.json);
            }
            _ => panic!("expected Session analyze mode"),
        }
    }

    #[test]
    fn parser_resolves_ticket_help_before_backend_target_authority() {
        match parse_args_from([
            "--backend",
            "http://unconfigured-backend.example",
            "ticket",
            "--help",
        ])
        .unwrap()
        {
            Mode::Ticket {
                cli: ticket_cli::TicketCli::Help,
                target: client::ResolvedTarget::Standalone,
            } => {}
            other => panic!("expected target-independent Ticket help, got {other:?}"),
        }
    }

    #[test]
    fn parse_ticket_help_uses_ticket_mode() {
        match parse_args_from(["ticket", "--help"]).unwrap() {
            Mode::Ticket {
                cli: ticket_cli::TicketCli::Help,
                target: client::ResolvedTarget::Standalone,
            } => {}
            _ => panic!("expected Ticket help mode"),
        }
    }

    #[test]
    fn workspace_creation_does_not_restore_removed_workspace_server_command() {
        let err = parse_args_from(["workspace", "serve", "--listen", "127.0.0.1:0"]).unwrap_err();
        assert_eq!(err.to_string(), "unknown yoi workspace subcommand `serve`");
    }

    #[test]
    fn parse_server_command_is_removed_from_yoi_surface() {
        let err = parse_args_from(["server", "identity", "show"]).unwrap_err();
        assert_eq!(err.to_string(), "unknown command `server`");
    }

    #[test]
    fn parse_keys_subcommand() {
        match parse_args_from(["keys"]).unwrap() {
            Mode::Keys => {}
            _ => panic!("expected Keys mode"),
        }
    }

    #[test]
    fn parse_setup_model_subcommand() {
        match parse_args_from(["setup-model"]).unwrap() {
            Mode::SetupModel => {}
            _ => panic!("expected SetupModel mode"),
        }
    }

    #[test]
    fn parse_setup_model_rejects_arguments() {
        let err = parse_args_from(["setup-model", "extra"]).unwrap_err();
        assert_eq!(err.to_string(), "yoi setup-model does not accept arguments");
    }

    #[test]
    fn plugin_cli_rejects_ambient_catalog_options() {
        for args in [
            vec!["plugin", "check", "plugin", "--workspace=/tmp/ws"],
            vec!["plugin", "check", "plugin", "--profile", "project:inspect"],
        ] {
            let error = parse_args_from(args).unwrap_err();
            assert!(
                error.0.contains("unknown yoi plugin"),
                "unexpected error: {error}"
            );
        }

        match parse_args_from(["plugin", "check", "plugin.yoi-plugin", "--json"]).unwrap() {
            Mode::Plugin(plugin_cli::PluginCliCommand::Check { input, args }) => {
                assert_eq!(input, PathBuf::from("plugin.yoi-plugin"));
                assert!(args.json);
            }
            _ => panic!("expected Plugin check mode"),
        }
    }

    #[test]
    fn plugin_authoring_never_resolves_a_connection_or_workspace() {
        struct NoConnection;
        impl CliConnectionResolver for NoConnection {
            fn resolve_connection(
                &self,
                _: CliCommand,
                _: cli_connection::CliConnectionInput<'_>,
            ) -> Result<Box<dyn Target>, ParseError> {
                panic!("offline Plugin authoring must not resolve a connection")
            }
        }
        for args in [
            vec!["plugin", "new", "rust-component-tool", "destination"],
            vec!["plugin", "check", "explicit.yoi-plugin"],
            vec![
                "--local",
                "plugin",
                "pack",
                "explicit",
                "--output=explicit.yoi-plugin",
            ],
        ] {
            let argv = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            assert!(matches!(
                parse_args_slice_with_connection_resolver(&argv, &NoConnection).unwrap(),
                Mode::Plugin(_)
            ));
        }
    }

    #[test]
    fn plugin_catalog_uses_backend_workspace_selection_and_rejects_local() {
        let resolver = DefaultBackendCliConnectionResolver {
            backend_url: "http://selected.example",
        };
        for args in [
            vec!["plugin", "list"],
            vec![
                "--backend",
                "http://selected.example",
                "plugin",
                "show",
                "installation",
            ],
            vec![
                "--workspace-id",
                "explicit-workspace",
                "plugin",
                "operation",
                "operation",
            ],
        ] {
            let argv = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            match parse_args_slice_with_connection_resolver(&argv, &resolver).unwrap() {
                Mode::PluginCatalog {
                    target:
                        client::ResolvedTarget::Backend {
                            base_url,
                            workspace_id,
                        },
                    ..
                } => {
                    assert_eq!(base_url, "http://selected.example");
                    assert_eq!(
                        workspace_id,
                        if args.contains(&"--workspace-id") {
                            "explicit-workspace"
                        } else {
                            "workspace-from-backend"
                        }
                    );
                }
                other => panic!("expected Backend Plugin catalog mode, got {other:?}"),
            }
        }
        let argv = ["--local", "plugin", "list"].map(str::to_string);
        assert!(
            parse_args_slice_with_connection_resolver(&argv, &resolver)
                .unwrap_err()
                .0
                .contains("requires a Backend")
        );
    }

    #[test]
    fn plugin_explicit_workspace_does_not_discover_repository_and_offline_backend_is_not_local() {
        let resolver = FixedCliConnectionResolver {
            backend_url: "http://selected.example",
        };
        let argv = ["--workspace-id", "explicit", "plugin", "list"].map(str::to_string);
        // This resolver has no repository discovery implementation.
        assert!(matches!(
            parse_args_slice_with_connection_resolver(&argv, &resolver).unwrap(),
            Mode::PluginCatalog { .. }
        ));
        let argv = ["plugin", "list"].map(str::to_string);
        assert!(
            parse_args_slice_with_connection_resolver(&argv, &OfflineBackendCliConnectionResolver)
                .unwrap_err()
                .0
                .contains("Backend is offline")
        );
    }

    #[test]
    fn parse_mcp_commands() {
        match parse_args_from(["mcp", "list", "--workspace=/tmp/ws", "--json"]).unwrap() {
            Mode::Mcp(mcp_cli::McpCliCommand::List(options)) => {
                assert_eq!(options.workspace, Some(PathBuf::from("/tmp/ws")));
                assert!(options.json);
            }
            _ => panic!("expected MCP list mode"),
        }

        match parse_args_from(["mcp", "show", "filesystem", "--profile", "project:mcp"]).unwrap() {
            Mode::Mcp(mcp_cli::McpCliCommand::Show { server, args }) => {
                assert_eq!(server, "filesystem");
                assert_eq!(args.profile.as_deref(), Some("project:mcp"));
            }
            _ => panic!("expected MCP show mode"),
        }

        match parse_args_from(["mcp", "tools", "filesystem"]).unwrap() {
            Mode::Mcp(mcp_cli::McpCliCommand::Tools { server, .. }) => {
                assert_eq!(server.as_deref(), Some("filesystem"));
            }
            _ => panic!("expected MCP tools mode"),
        }

        match parse_args_from(["mcp", "resources"]).unwrap() {
            Mode::Mcp(mcp_cli::McpCliCommand::Resources { server, .. }) => {
                assert!(server.is_none());
            }
            _ => panic!("expected MCP resources mode"),
        }

        match parse_args_from(["mcp", "prompts", "filesystem"]).unwrap() {
            Mode::Mcp(mcp_cli::McpCliCommand::Prompts { server, .. }) => {
                assert_eq!(server.as_deref(), Some("filesystem"));
            }
            _ => panic!("expected MCP prompts mode"),
        }
    }

    #[test]
    fn parse_mcp_rejects_usage_errors() {
        let err = parse_args_from(["mcp", "show"]).unwrap_err();
        assert_eq!(err.to_string(), "yoi mcp show requires a server name");
        let err = parse_args_from(["mcp", "list", "extra"]).unwrap_err();
        assert_eq!(
            err.to_string(),
            "yoi mcp list does not accept positional arguments"
        );
    }

    #[test]
    fn parse_rejects_legacy_resume_flags() {
        let cases = [
            (vec!["-r".to_string()], "unknown argument: -r"),
            (
                vec![
                    "--worker".to_string(),
                    "agent".to_string(),
                    "-r".to_string(),
                ],
                "unknown argument: -r",
            ),
        ];

        for (args, message) in cases {
            let err = parse_args_from(args).unwrap_err();
            assert_eq!(err.to_string(), message);
        }
    }

    #[test]
    fn parse_resume_rejects_workspace_with_all() {
        let err = parse_args_from(["resume", "--workspace", "/tmp/ws", "--all"]).unwrap_err();
        assert_eq!(
            err.to_string(),
            "yoi resume --all and --workspace are mutually exclusive"
        );
    }

    #[test]
    fn parse_profile_spawn_mode() {
        match parse_args_from([
            "--workspace",
            "/tmp/other-workspace",
            "--profile",
            "project:companion",
            "--worker",
            "agent",
        ])
        .unwrap()
        {
            Mode::Tui {
                mode:
                    LaunchMode::Spawn {
                        worker_name,
                        profile,
                        subject_id: None,
                    },
                workspace_root,
                ..
            } => {
                assert_eq!(worker_name, Some("agent".to_string()));
                assert_eq!(profile, Some("project:companion".to_string()));
                assert_eq!(workspace_root, PathBuf::from("/tmp/other-workspace"));
            }
            _ => panic!("expected Spawn mode"),
        }
    }

    #[test]
    fn parse_dashboard_word_is_not_an_alias_or_worker_name() {
        let err = parse_args_from(["dashboard"]).unwrap_err();
        assert_eq!(err.to_string(), "unknown command `dashboard`");
    }

    #[test]
    fn parse_multi_flag_is_not_a_launch_alias() {
        let err = parse_args_from(["--multi"]).unwrap_err();
        assert_eq!(err.to_string(), "unknown argument: --multi");
    }

    #[test]
    fn parse_top_level_help() {
        match parse_args_from(["--help"]).unwrap() {
            Mode::Help => {}
            _ => panic!("expected Help mode"),
        }
    }

    #[test]
    fn parse_workers_help_is_backend_only_and_target_independent() {
        match parse_args_from(["workers", "--help"]).unwrap() {
            Mode::WorkersHelp => {}
            other => panic!("expected WorkersHelp mode, got {other:?}"),
        }
        assert!(WORKERS_HELP.contains("selected Backend Workspace"));
        assert!(WORKERS_HELP.contains("--local resume"));
        assert!(!WORKERS_HELP.contains("[--local|--backend"));
        assert!(!WORKERS_HELP.contains("local Worker records"));
    }

    #[test]
    fn parse_resume_help_uses_standalone_worker_store_terminology() {
        match parse_args_from(["resume", "--help"]).unwrap() {
            Mode::ResumeHelp => {}
            _ => panic!("expected ResumeHelp mode"),
        }
        assert!(RESUME_HELP.contains("Standalone Worker store"));
        assert!(RESUME_HELP.contains("Backend stopped-Worker picker"));
        assert!(!RESUME_HELP.contains("local Worker records"));
        assert!(!RESUME_HELP.contains("local workspace"));
    }

    #[test]
    fn parse_backend_panel_uses_backend_dashboard_only() {
        match parse_args_from([
            "--backend",
            "http://127.0.0.1:8787",
            "--workspace-id",
            "workspace-a",
            "panel",
        ])
        .unwrap()
        {
            Mode::Tui {
                target,
                mode: LaunchMode::Panel,
                ..
            } => assert_eq!(target.kind(), TargetKind::Backend),
            other => panic!("expected Backend Panel mode, got {other:?}"),
        }
    }

    #[test]
    fn parse_config_requires_explicit_workspace_and_never_uses_git_discovery() {
        for args in [
            vec!["config", "pull", "--dir=checkout"],
            vec![
                "--local",
                "--workspace-id",
                "w",
                "config",
                "pull",
                "--dir=checkout",
            ],
        ] {
            assert!(parse_args_from(args).is_err());
        }
        match parse_args_from([
            "--backend",
            "https://backend.example",
            "--workspace-id",
            "workspace-a",
            "config",
            "pull",
            "--dir=checkout",
        ])
        .unwrap()
        {
            Mode::Config {
                options: Some(options),
                backend,
                workspace,
            } => {
                assert_eq!(backend, "https://backend.example");
                assert_eq!(workspace, "workspace-a");
                assert_eq!(options.command, config_cli::Command::Pull);
            }
            other => panic!("unexpected config mode: {other:?}"),
        }
        assert!(matches!(
            parse_args_from(["config", "--help"]).unwrap(),
            Mode::Config { options: None, .. }
        ));
    }

    #[test]
    fn parse_panel_rejects_removed_host_local_restore_path() {
        let err = parse_args_from([
            "--backend",
            "http://127.0.0.1:8787",
            "--workspace-id",
            "workspace-a",
            "panel",
            "-r",
        ])
        .unwrap_err();
        assert!(err.to_string().contains("removed host-local Worker path"));
    }
}
