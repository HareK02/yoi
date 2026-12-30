use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

#[cfg(unix)]
mod postgres_catalog_cli;

use chrono::Utc;
use tokio::net::TcpListener;
use yoi_workspace_server::store::{
    AccountRecord, ApiTokenRecord, SqliteWorkspaceStore, UserRecord,
};
use yoi_workspace_server::{
    ControlPlaneStore, ResolvedWorkspaceBackendConfig, ServerConfig, ServerHostConfigFile,
    WorkspaceRecord, server::CatalogLaunch,
};

#[derive(Debug)]
enum Command {
    Serve(ServeOptions),
    InitConfig { path: Option<PathBuf> },
    Migrate(MigrateOptions),
    ImportSqlite(ImportSqliteOptions),
    BootstrapAuth(BootstrapAuthOptions),
    HostingAdmin(HostingAdminOptions),
    Skills(SkillsCommand),
    Help,
}

#[derive(Debug)]
struct ServeOptions {
    listen: Option<SocketAddr>,
    config: Option<PathBuf>,
    postgres: Option<PostgresSelection>,
    initialize_empty_catalog: bool,
}

#[derive(Debug)]
struct PostgresSelection {
    #[cfg_attr(not(unix), allow(dead_code))]
    path: PathBuf,
    validation: bool,
}

impl PostgresSelection {
    fn new(path: impl Into<PathBuf>, flag: &str) -> Self {
        Self {
            path: path.into(),
            validation: flag == "--catalog-validation",
        }
    }

    fn require_supported(&self) -> Result<(), CliError> {
        if self.validation && !cfg!(all(unix, feature = "postgres-catalog-validation")) {
            return Err(CliError(
                "catalog validation is not available in this build".into(),
            ));
        }
        if !cfg!(unix) {
            return Err(CliError(
                "the PostgreSQL catalog requires Unix sockets".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
struct MigrateOptions {
    database: Option<PathBuf>,
    dry_run: bool,
    help: bool,
}

#[derive(Debug)]
struct ImportSqliteOptions {
    #[cfg_attr(not(unix), allow(dead_code))]
    input: SqliteImportInput,
    postgres: PostgresSelection,
    #[cfg_attr(not(unix), allow(dead_code))]
    verify_only: bool,
}

#[derive(Debug)]
#[cfg_attr(not(unix), allow(dead_code))]
enum SqliteImportInput {
    Source(PathBuf),
    Archive(PathBuf),
}

#[derive(Debug)]
struct BootstrapAuthOptions {
    handle: String,
    display_name: Option<String>,
    label: Option<String>,
}

#[derive(Debug)]
struct HostingAdminOptions {
    handle: String,
    create_user: bool,
    database: Option<PathBuf>,
    postgres: Option<PostgresSelection>,
}

#[derive(Debug)]
struct SkillWorkspaceOptions {
    workspace_id: String,
    postgres: Option<PostgresSelection>,
}

#[derive(Debug)]
enum SkillsCommand {
    List(SkillWorkspaceOptions),
    Lint(SkillWorkspaceOptions),
    Show {
        options: SkillWorkspaceOptions,
        name: String,
    },
}

#[derive(Debug)]
struct CliError(String);

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CliError {}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("yoi-server: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    match parse_command(&args)? {
        Command::Serve(options) => run_serve(options).await,
        Command::InitConfig { path } => run_init_config(path),
        Command::Migrate(options) => run_migrate(options),
        Command::ImportSqlite(options) => {
            options.postgres.require_supported()?;
            #[cfg(unix)]
            return Ok(postgres_catalog_cli::import_sqlite(options).await?);
            #[cfg(not(unix))]
            unreachable!("require_supported rejects non-Unix catalog commands");
        }
        Command::BootstrapAuth(options) => run_bootstrap_auth(options),
        Command::HostingAdmin(options) => run_hosting_admin(options).await,
        Command::Skills(command) => run_skills(command).await,
        Command::Help => Ok(()),
    }
}

fn parse_command(args: &[String]) -> Result<Command, CliError> {
    let Some((command, rest)) = args.split_first() else {
        print_help();
        return Ok(Command::Help);
    };

    // The explicit legacy selector is a leading mode argument, not a value
    // discovered in an option's payload or an environment-based fallback.
    let (legacy, rest) = match (command.as_str(), rest.split_first()) {
        (
            "serve" | "hosting-admin" | "skills" | "bootstrap-auth" | "migrate",
            Some((flag, options)),
        ) if flag == "--legacy-sqlite" => (true, options),
        _ => (false, rest),
    };

    match command.as_str() {
        "init-config" => {
            if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
                print_init_config_help();
                return Ok(Command::Help);
            }
            Ok(Command::InitConfig {
                path: parse_init_config_options(rest)?,
            })
        }
        "migrate" => {
            let options = parse_migrate_options(rest)?;
            if !options.help {
                require_legacy_sqlite(command, legacy)?;
            }
            Ok(Command::Migrate(options))
        }
        "import-sqlite" => {
            if matches!(rest, [arg] if arg == "--help" || arg == "-h") {
                print_import_sqlite_help();
                return Ok(Command::Help);
            }
            Ok(Command::ImportSqlite(parse_import_sqlite_options(rest)?))
        }
        "bootstrap-auth" => {
            if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
                print_help();
                return Ok(Command::Help);
            }
            let options = parse_bootstrap_auth_options(rest)?;
            require_legacy_sqlite(command, legacy)?;
            Ok(Command::BootstrapAuth(options))
        }
        "hosting-admin" => {
            if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
                print_hosting_admin_help();
                return Ok(Command::Help);
            }
            let options = parse_hosting_admin_options(rest)?;
            require_catalog_selection(command, legacy, options.postgres.is_some())?;
            Ok(Command::HostingAdmin(options))
        }
        "skills" => {
            let command = parse_skills_command(rest)?;
            if let Command::Skills(skills) = &command {
                require_catalog_selection("skills", legacy, skills.options().postgres.is_some())?;
            }
            Ok(command)
        }
        "serve" => {
            if rest.iter().any(|arg| arg == "--help" || arg == "-h") {
                print_serve_help();
                return Ok(Command::Help);
            }
            let options = parse_serve_options(rest)?;
            require_catalog_selection(command, legacy, options.postgres.is_some())?;
            Ok(Command::Serve(options))
        }
        "--help" | "-h" => {
            print_help();
            Ok(Command::Help)
        }
        other => Err(CliError(format!(
            "unknown command `{other}`; expected `hosting-admin`, `bootstrap-auth`, `migrate`, `import-sqlite`, `skills`, `init-config`, or `serve`"
        ))),
    }
}

fn require_catalog_selection(command: &str, legacy: bool, postgres: bool) -> Result<(), CliError> {
    match (legacy, postgres) {
        (true, false) | (false, true) => Ok(()),
        (false, false) => Err(CliError(format!(
            "{command} requires --postgres-catalog <PATH>; for offline legacy use, place --legacy-sqlite immediately after {command}"
        ))),
        (true, true) => Err(CliError(format!(
            "{command} cannot combine --legacy-sqlite with a PostgreSQL selector"
        ))),
    }
}

fn require_legacy_sqlite(command: &str, legacy: bool) -> Result<(), CliError> {
    if legacy {
        return Ok(());
    }
    Err(CliError(format!(
        "{command} is SQLite-only; place --legacy-sqlite immediately after {command}"
    )))
}

impl SkillsCommand {
    fn options(&self) -> &SkillWorkspaceOptions {
        match self {
            Self::List(options) | Self::Lint(options) | Self::Show { options, .. } => options,
        }
    }
}

async fn run_skills(command: SkillsCommand) -> Result<(), Box<dyn std::error::Error>> {
    let state = load_skill_workspace_config(command.options()).await?;
    match command {
        SkillsCommand::List(_) => {
            let catalog = yoi_workspace_server::skills::catalog(&state)?;
            println!("{}", serde_json::to_string_pretty(&catalog)?);
        }
        SkillsCommand::Lint(_) => {
            let catalog = yoi_workspace_server::skills::lint(&state)?;
            println!("{}", serde_json::to_string_pretty(&catalog)?);
            if catalog
                .diagnostics
                .iter()
                .chain(
                    catalog
                        .entries
                        .iter()
                        .flat_map(|entry| entry.diagnostics.iter()),
                )
                .any(|diagnostic| {
                    diagnostic.severity == worker::skill::SkillDiagnosticSeverity::Error
                })
            {
                return Err(Box::new(CliError("Skill lint found errors".to_string())));
            }
        }
        SkillsCommand::Show { name, .. } => {
            let detail = yoi_workspace_server::skills::detail(&state, &name)?;
            println!("{}", serde_json::to_string_pretty(&detail)?);
        }
    }
    Ok(())
}

async fn load_skill_workspace_config(
    options: &SkillWorkspaceOptions,
) -> Result<yoi_workspace_server::config_source::WorkspaceConfigState, Box<dyn std::error::Error>> {
    let workspace_id = &options.workspace_id;
    if let Some(selection) = &options.postgres {
        selection.require_supported()?;
        #[cfg(unix)]
        return Ok(postgres_catalog_cli::read_workspace_config(selection, workspace_id).await?);
        #[cfg(not(unix))]
        unreachable!("PostgreSQL catalog selection was rejected");
    }
    let store = SqliteWorkspaceStore::open(ServerConfig::default_server_database_path())?;
    store.load_workspace_config(workspace_id)?.ok_or_else(|| {
        Box::new(CliError(format!(
            "Workspace `{workspace_id}` has no active config snapshot"
        ))) as Box<dyn std::error::Error>
    })
}

fn run_migrate(options: MigrateOptions) -> Result<(), Box<dyn std::error::Error>> {
    if options.help {
        print_migrate_help();
        return Ok(());
    }
    let database_path = options
        .database
        .unwrap_or_else(ServerConfig::default_server_database_path);
    let plan = if options.dry_run {
        SqliteWorkspaceStore::migration_plan(&database_path)?
    } else {
        SqliteWorkspaceStore::migrate_database(&database_path)?
    };

    println!("server_db={}", database_path.display());
    println!("current_schema_version={}", plan.current_schema_version);
    println!("target_schema_version={}", plan.target_schema_version);
    println!("migration_required={}", plan.migration_required());
    for migration in &plan.migrations {
        println!("migration={} {}", migration.version, migration.name);
    }
    println!(
        "result={}",
        if options.dry_run {
            "dry-run-validated"
        } else if plan.migration_required() {
            "migrated"
        } else {
            "unchanged"
        }
    );
    Ok(())
}

fn open_sqlite_server_catalog(
    database_path: &Path,
) -> Result<SqliteWorkspaceStore, Box<dyn std::error::Error>> {
    if let Some(parent) = database_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    Ok(SqliteWorkspaceStore::open(database_path)?)
}

async fn run_hosting_admin(options: HostingAdminOptions) -> Result<(), Box<dyn std::error::Error>> {
    let setup = if let Some(selection) = options.postgres {
        if options.database.is_some() {
            return Err(
                CliError("--database cannot be combined with PostgreSQL selection".into()).into(),
            );
        }
        selection.require_supported()?;
        #[cfg(unix)]
        {
            postgres_catalog_cli::setup_admin(&selection, &options.handle, options.create_user)
                .await?
        }
        #[cfg(not(unix))]
        unreachable!("PostgreSQL catalog selection was rejected")
    } else {
        let database_path = options
            .database
            .unwrap_or_else(ServerConfig::default_server_database_path);
        let store = open_sqlite_server_catalog(&database_path)?;
        store.setup_hosting_admin(&options.handle, options.create_user)?
    };
    let mut output = serde_json::json!({
        "user": {
            "user_id": setup.user.user_id,
            "account_id": setup.user.account_id,
            "handle": setup.user.handle,
            "display_name": setup.user.display_name,
        },
        "hosting_admin": true,
    });
    if let Some(bearer) = setup.initial_bearer {
        output["access_token"] = bearer.access_token.into();
        output["expires_at"] = bearer.expires_at.into();
        output["token_type"] = "bearer".into();
    }
    // Explicit trusted host setup is the only place this secret is printed.
    println!("{}", serde_json::to_string(&output)?);
    Ok(())
}

fn parse_hosting_admin_options(args: &[String]) -> Result<HostingAdminOptions, CliError> {
    let mut handle = None;
    let mut database = None;
    let mut postgres = None;
    let mut create_user = false;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--create-user" {
            if create_user {
                return Err(CliError("--create-user must be provided only once".into()));
            }
            create_user = true;
            index += 1;
            continue;
        }
        let (name, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(name, value)| (name, Some(value)));
        let value = match inline {
            Some(value) => value.to_string(),
            None => {
                index += 1;
                args.get(index)
                    .filter(|value| !value.starts_with("--"))
                    .ok_or_else(|| CliError(format!("{name} requires a value")))?
                    .clone()
            }
        };
        if value.is_empty() {
            return Err(CliError(format!("{name} requires a value")));
        }
        match name {
            "--handle" if handle.is_none() => handle = Some(value),
            "--database" if database.is_none() => database = Some(value),
            "--postgres-catalog" | "--catalog-validation" if postgres.is_none() => {
                postgres = Some(PostgresSelection::new(value, name));
            }
            "--postgres-catalog" | "--catalog-validation" => {
                return Err(CliError("select at most one PostgreSQL catalog".into()));
            }
            "--handle" | "--database" => {
                return Err(CliError(format!("{name} must be provided only once")));
            }
            other => return Err(CliError(format!("unknown hosting-admin option {other}"))),
        }
        index += 1;
    }
    Ok(HostingAdminOptions {
        handle: handle.ok_or_else(|| CliError("hosting-admin requires --handle".into()))?,
        create_user,
        database: database.map(PathBuf::from),
        postgres,
    })
}

fn run_bootstrap_auth(options: BootstrapAuthOptions) -> Result<(), Box<dyn std::error::Error>> {
    let database_path = ServerConfig::default_server_database_path();
    if let Some(parent) = database_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let store = SqliteWorkspaceStore::open(&database_path)?;
    if !store.list_workspaces()?.is_empty() {
        return Err(Box::new(CliError(
            "bootstrap-auth is available only before the first Workspace is created".to_string(),
        )));
    }

    let handle = yoi_workspace_server::auth::normalize_handle(&options.handle)?;
    let display_name = options
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(&handle)
        .to_string();
    let now = yoi_workspace_server::auth::now_rfc3339();
    let user = match store.any_user()? {
        Some(user) if user.handle == handle => user,
        Some(_) => {
            return Err(Box::new(CliError(
                "bootstrap-auth refuses to replace an existing bootstrap user".to_string(),
            )));
        }
        None => {
            let account_id = yoi_workspace_server::auth::new_id("acct-user");
            store.upsert_account(&AccountRecord {
                account_id: account_id.clone(),
                kind: "user".to_string(),
                handle: handle.clone(),
                display_name: display_name.clone(),
                created_at: now.clone(),
                updated_at: now.clone(),
            })?;
            let user = UserRecord {
                user_id: yoi_workspace_server::auth::new_id("user"),
                account_id,
                handle,
                display_name,
                created_at: now.clone(),
                updated_at: now.clone(),
            };
            store.upsert_user(&user)?;
            user
        }
    };

    let access_token = yoi_workspace_server::auth::mint_secret("yoi_api");
    store.create_api_token(&ApiTokenRecord {
        token_id: yoi_workspace_server::auth::new_id("api-token"),
        token_hash: yoi_workspace_server::auth::token_hash(&access_token),
        user_id: user.user_id.clone(),
        label: options
            .label
            .unwrap_or_else(|| "initial host setup".to_string()),
        created_at: now,
        expires_at: None,
        revoked_at: None,
        last_used_at: None,
    })?;
    println!(
        "{}",
        serde_json::to_string(&serde_json::json!({
            "access_token": access_token,
            "token_type": "bearer",
            "user": {
                "user_id": user.user_id,
                "account_id": user.account_id,
                "handle": user.handle,
                "display_name": user.display_name,
            }
        }))?
    );
    Ok(())
}

fn parse_bootstrap_auth_options(args: &[String]) -> Result<BootstrapAuthOptions, CliError> {
    let mut handle = None;
    let mut display_name = None;
    let mut label = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let (field, target) = match arg.as_str() {
            "--handle" => ("--handle", &mut handle),
            "--display-name" => ("--display-name", &mut display_name),
            "--label" => ("--label", &mut label),
            _ if arg.starts_with("--handle=") => {
                handle = Some(value_after_equals(arg, "--handle")?.to_string());
                index += 1;
                continue;
            }
            _ if arg.starts_with("--display-name=") => {
                display_name = Some(value_after_equals(arg, "--display-name")?.to_string());
                index += 1;
                continue;
            }
            _ if arg.starts_with("--label=") => {
                label = Some(value_after_equals(arg, "--label")?.to_string());
                index += 1;
                continue;
            }
            other => return Err(CliError(format!("unknown bootstrap-auth option `{other}`"))),
        };
        index += 1;
        let value = args
            .get(index)
            .filter(|v| !v.starts_with("--"))
            .ok_or_else(|| CliError(format!("{field} requires a value")))?;
        if target.replace(value.clone()).is_some() {
            return Err(CliError(format!("{field} must be provided only once")));
        }
        index += 1;
    }
    let handle = handle.ok_or_else(|| CliError("bootstrap-auth requires --handle".to_string()))?;
    Ok(BootstrapAuthOptions {
        handle,
        display_name,
        label,
    })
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

async fn run_serve(options: ServeOptions) -> Result<(), Box<dyn std::error::Error>> {
    init_serve_tracing();
    let (catalog, listener) = select_catalog_launch(options).await?;
    Ok(catalog.serve(listener, shutdown_signal()).await?)
}

async fn select_catalog_launch(
    options: ServeOptions,
) -> Result<(CatalogLaunch, TcpListener), Box<dyn std::error::Error>> {
    if let Some(selection) = options.postgres {
        if options.config.is_some() {
            return Err(
                CliError("--config cannot be combined with PostgreSQL selection".into()).into(),
            );
        }
        selection.require_supported()?;
        #[cfg(unix)]
        return Ok(postgres_catalog_cli::select_for_serve(
            &selection,
            options.listen,
            options.initialize_empty_catalog,
        )
        .await?);
        #[cfg(not(unix))]
        unreachable!("PostgreSQL catalog selection was rejected");
    }
    if options.initialize_empty_catalog {
        return Err(CliError(
            "--initialize-empty-catalog requires explicit PostgreSQL selection".into(),
        )
        .into());
    }
    let host_config = match options.config.as_ref() {
        Some(path) => ServerHostConfigFile::load_from_path(path)?,
        None => ServerHostConfigFile::load_default()?,
    };
    let database_path = ServerConfig::default_server_database_path();
    let store: Arc<dyn ControlPlaneStore> = Arc::new(open_sqlite_server_catalog(&database_path)?);
    let workspaces = {
        let store = store.clone();
        store
            .db_executor()
            .run(move || store.list_workspaces())
            .await?
    };
    let (workspace, workspace_execution_root) = if let Some(workspace) = workspaces.first() {
        (
            workspace.clone(),
            workspace_execution_root_from_server_data(workspace)?,
        )
    } else {
        let now = Utc::now().to_rfc3339();
        (
            WorkspaceRecord {
                workspace_id: "00000000-0000-0000-0000-000000000000".to_string(),
                owner_account_id: "00000000-0000-0000-0000-000000000000".to_string(),
                created_at: now.clone(),
                updated_at: now,
                display_name: "Server bootstrap".to_string(),
                state: "bootstrap".to_string(),
            },
            ServerConfig::default_server_data_root(),
        )
    };
    let mut resolved = ResolvedWorkspaceBackendConfig::local_dev(
        &workspace_execution_root,
        workspace,
        &host_config,
    )?;
    resolved.database_path = database_path.clone();
    resolved.server.database_path = database_path.clone();
    if let Some(listen) = options.listen {
        resolved = resolved.with_listen(listen);
    }

    let listener = TcpListener::bind(resolved.listen).await?;
    let local_addr = listener.local_addr()?;
    if resolved.server.backend_base_url.is_none() {
        resolved = resolved.with_backend_base_url(format!("http://{local_addr}"));
    }
    eprintln!(
        "yoi-server: serving {} workspace(s) from server DB `{}` on http://{}",
        workspaces.len(),
        database_path.display(),
        local_addr
    );
    Ok((CatalogLaunch::workspace(resolved.server, store), listener))
}

fn workspace_execution_root_from_server_data(
    workspace: &WorkspaceRecord,
) -> Result<PathBuf, CliError> {
    Ok(ServerConfig::default_workspace_backend_data_root(
        &workspace.workspace_id,
    ))
}

fn parse_skills_command(args: &[String]) -> Result<Command, CliError> {
    let Some((subcommand, rest)) = args.split_first() else {
        print_skills_help();
        return Ok(Command::Help);
    };
    match subcommand.as_str() {
        "list" => Ok(Command::Skills(SkillsCommand::List(
            parse_skill_workspace_options(rest)?,
        ))),
        "lint" => Ok(Command::Skills(SkillsCommand::Lint(
            parse_skill_workspace_options(rest)?,
        ))),
        "show" => {
            let Some((name, rest)) = rest
                .split_first()
                .filter(|(name, _)| !name.starts_with('-') && !name.trim().is_empty())
            else {
                return Err(CliError(
                    "skills show requires a Skill name before options".into(),
                ));
            };
            Ok(Command::Skills(SkillsCommand::Show {
                options: parse_skill_workspace_options(rest)?,
                name: name.to_string(),
            }))
        }
        "--help" | "-h" => {
            print_skills_help();
            Ok(Command::Help)
        }
        other => Err(CliError(format!(
            "unknown skills subcommand `{other}`; expected `list`, `lint`, or `show`"
        ))),
    }
}

fn parse_skill_workspace_options(args: &[String]) -> Result<SkillWorkspaceOptions, CliError> {
    let mut workspace_id = None;
    let mut postgres = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (option, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(key, value)| (key, Some(value)));
        if !matches!(option, "--workspace" | "--postgres-catalog") {
            return Err(CliError(format!("unknown skills option `{arg}`")));
        }
        let value = inline
            .or_else(|| {
                iter.next()
                    .map(String::as_str)
                    .filter(|value| !value.starts_with('-'))
            })
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| CliError(format!("{option} requires a value")))?;
        match option {
            "--workspace" if workspace_id.is_none() => workspace_id = Some(value.to_owned()),
            "--postgres-catalog" if postgres.is_none() => {
                postgres = Some(PostgresSelection::new(value, option))
            }
            _ => return Err(CliError(format!("{option} must be provided only once"))),
        }
    }
    let workspace_id = workspace_id.ok_or_else(|| {
        CliError("skills commands require --workspace <workspace-id>".to_string())
    })?;
    Ok(SkillWorkspaceOptions {
        workspace_id,
        postgres,
    })
}

fn parse_import_sqlite_options(args: &[String]) -> Result<ImportSqliteOptions, CliError> {
    let mut input = None;
    let mut postgres = None;
    let mut verify_only = false;
    let mut iter = args.iter().map(String::as_str);
    while let Some(arg) = iter.next() {
        match arg {
            "--source" | "--archive" | "--postgres-catalog" => {}
            "--verify-only" if !verify_only => {
                verify_only = true;
                continue;
            }
            "--verify-only" => {
                return Err(CliError("--verify-only must be provided only once".into()));
            }
            _ => return Err(CliError(format!("unknown import-sqlite option `{arg}`"))),
        };
        let value = iter
            .next()
            .filter(|value| !value.starts_with('-') && !value.trim().is_empty())
            .ok_or_else(|| CliError(format!("{arg} requires a path")))?;
        match arg {
            "--source" | "--archive" if input.is_none() => {
                input = Some(if arg == "--source" {
                    SqliteImportInput::Source(value.into())
                } else {
                    SqliteImportInput::Archive(value.into())
                });
            }
            "--postgres-catalog" if postgres.is_none() => postgres = Some(value),
            "--postgres-catalog" => {
                return Err(CliError(
                    "--postgres-catalog must be provided only once".into(),
                ));
            }
            _ => {
                return Err(CliError(
                    "provide exactly one --source <PATH> or --archive <PATH>".into(),
                ));
            }
        }
    }
    let input = input.ok_or_else(|| {
        CliError("import-sqlite requires --source <PATH> or --archive <PATH>".into())
    })?;
    let postgres = postgres
        .ok_or_else(|| CliError("import-sqlite requires --postgres-catalog <PATH>".into()))?;
    Ok(ImportSqliteOptions {
        input,
        postgres: PostgresSelection::new(postgres, "--postgres-catalog"),
        verify_only,
    })
}

fn parse_migrate_options(args: &[String]) -> Result<MigrateOptions, CliError> {
    let mut database = None;
    let mut dry_run = false;
    let mut help = false;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "--database" => {
                index += 1;
                let value = args
                    .get(index)
                    .filter(|v| !v.starts_with("--"))
                    .ok_or_else(|| CliError("--database requires a path".to_string()))?;
                database = Some(PathBuf::from(value));
            }
            _ if arg.starts_with("--database=") => {
                database = Some(PathBuf::from(value_after_equals(arg, "--database")?));
            }
            "--dry-run" => dry_run = true,
            "--help" | "-h" => help = true,
            _ if arg.starts_with('-') => {
                return Err(CliError(format!("unknown migrate option `{arg}`")));
            }
            _ => {
                return Err(CliError(format!(
                    "unexpected positional argument `{arg}`; use --database <PATH>"
                )));
            }
        }
        index += 1;
    }
    Ok(MigrateOptions {
        database,
        dry_run,
        help,
    })
}

fn run_init_config(path: Option<PathBuf>) -> Result<(), Box<dyn std::error::Error>> {
    let path = path
        .or_else(ServerHostConfigFile::default_path)
        .ok_or_else(|| {
            CliError("Server config directory is unavailable; specify --config <PATH>".into())
        })?;
    ServerHostConfigFile::create_template(&path)?;
    println!(
        "Created `{}`. Set [browser] public_urls to your actual browser origins before running serve; the commented example is not active.",
        path.display()
    );
    Ok(())
}

fn parse_init_config_options(args: &[String]) -> Result<Option<PathBuf>, CliError> {
    match args {
        [] => Ok(None),
        [flag, value]
            if flag == "--config" && !value.trim().is_empty() && !value.starts_with('-') =>
        {
            Ok(Some(PathBuf::from(value)))
        }
        [arg] if arg.starts_with("--config=") => {
            let value = value_after_equals(arg, "--config")?;
            if value.trim().is_empty() {
                return Err(CliError("--config requires a path".into()));
            }
            Ok(Some(PathBuf::from(value)))
        }
        _ => Err(CliError(
            "expected `init-config [--config <PATH>]`; existing files are never overwritten".into(),
        )),
    }
}

fn print_init_config_help() {
    println!(
        "yoi-server init-config\n\nUsage:\n  yoi-server init-config [--config <PATH>]\n\nCreates a commented server.toml template at the explicit path or the Yoi config directory. Never overwrites existing files. Set browser.public_urls before starting the Server; generating the template does not enable any browser origin."
    );
}

fn parse_serve_options(args: &[String]) -> Result<ServeOptions, CliError> {
    let mut listen = None;
    let mut config = None;
    let mut postgres = None;
    let mut initialize_empty_catalog = false;

    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "--listen" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| CliError("--listen requires a value".to_string()))?;
                listen = Some(parse_listen(value)?);
            }
            _ if arg.starts_with("--listen=") => {
                listen = Some(parse_listen(value_after_equals(arg, "--listen")?)?);
            }
            "--config" => {
                index += 1;
                let value = args
                    .get(index)
                    .filter(|v| !v.starts_with("--"))
                    .ok_or_else(|| CliError("--config requires a path".to_string()))?;
                config = Some(PathBuf::from(value));
            }
            _ if arg.starts_with("--config=") => {
                config = Some(PathBuf::from(value_after_equals(arg, "--config")?));
            }
            "--initialize-empty-catalog" if !initialize_empty_catalog => {
                initialize_empty_catalog = true;
            }
            "--postgres-catalog" | "--catalog-validation" if postgres.is_none() => {
                index += 1;
                let value = args
                    .get(index)
                    .filter(|value| !value.is_empty() && !value.starts_with("--"))
                    .ok_or_else(|| CliError(format!("{arg} requires a path")))?;
                postgres = Some(PostgresSelection::new(value, arg));
            }
            _ if postgres.is_none()
                && (arg.starts_with("--postgres-catalog=")
                    || arg.starts_with("--catalog-validation=")) =>
            {
                let (flag, _) = arg.split_once('=').expect("matched flag with value");
                postgres = Some(PostgresSelection::new(value_after_equals(arg, flag)?, flag));
            }
            _ if arg.starts_with('-') => {
                return Err(CliError(format!("unknown serve option `{arg}`")));
            }
            _ => {
                return Err(CliError(format!(
                    "unexpected positional argument `{arg}`; serve reads the workspace from the server DB"
                )));
            }
        }
        index += 1;
    }

    Ok(ServeOptions {
        listen,
        config,
        postgres,
        initialize_empty_catalog,
    })
}

fn value_after_equals<'a>(arg: &'a str, flag: &str) -> Result<&'a str, CliError> {
    let value = arg
        .strip_prefix(flag)
        .and_then(|rest| rest.strip_prefix('='))
        .unwrap_or_default();
    if value.is_empty() {
        return Err(CliError(format!("{flag} requires a value")));
    }
    Ok(value)
}

fn parse_listen(value: &str) -> Result<SocketAddr, CliError> {
    value
        .parse()
        .map_err(|_| CliError(format!("invalid --listen address `{value}`")))
}

fn print_help() {
    println!(
        "yoi-server\n\nUsage:\n  yoi-server hosting-admin (--postgres-catalog <PATH> | --legacy-sqlite) --handle <HANDLE> [OPTIONS]\n  yoi-server bootstrap-auth --legacy-sqlite --handle <HANDLE> [--display-name <NAME>] [--label <LABEL>]\n  yoi-server migrate --legacy-sqlite [--dry-run] [--database <PATH>]\n  yoi-server import-sqlite (--source <PATH> | --archive <PATH>) --postgres-catalog <PATH> [--verify-only]\n  yoi-server skills [--legacy-sqlite] <COMMAND> [OPTIONS]\n  yoi-server init-config [--config <PATH>]\n  yoi-server serve (--postgres-catalog <PATH> | --legacy-sqlite) [OPTIONS]\n\nOptions:\n  -h, --help    Print help"
    );
}

fn print_hosting_admin_help() {
    println!(
        "yoi-server hosting-admin\n\nUsage:\n  yoi-server hosting-admin (--postgres-catalog <PATH> | --legacy-sqlite) --handle <HANDLE> [OPTIONS]\n\nDescription:\n  Trusted host-only explicit administrator setup. By default selects an existing known user and grants hosting authority without issuing credentials. --create-user requires a new handle and atomically creates the user, grant and initial bearer (15-minute expiry), printed once to private stdout. For SQLite, open /hosting/setup on this Server's trusted HTTPS origin (or localhost), enter the token, add a passkey, then explicitly sign in with that key before opening /hosting/settings. PostgreSQL serving is loopback-only and does not expose these browser setup/settings routes. Repeating creation fails, never refreshing credentials. Neither mode enables public self-registration. Existing Workspace permissions are unchanged.\n\nOptions:\n      --handle <HANDLE>  Known user handle, or new handle with --create-user\n      --create-user      Explicitly create a new user and print its initial bearer\n      --database <PATH>  SQLite Server DB path (default: canonical Yoi server DB)\n      --postgres-catalog <PATH>  Explicit PostgreSQL catalog configuration\n  -h, --help             Print help"
    );
}

fn print_migrate_help() {
    println!(
        "yoi-server migrate\n\nUsage:\n  yoi-server migrate --legacy-sqlite [OPTIONS]\n\nDescription:\n  Validates and applies every retained Server DB schema migration in order. --dry-run copies the database into memory and runs the same migration path without changing the source database. Stop yoi-server before applying migrations.\n\nOptions:\n      --database <PATH>  Server DB path (default: canonical Yoi server DB)\n      --dry-run          Validate the complete migration without changing the source DB\n  -h, --help             Print help"
    );
}

fn print_import_sqlite_help() {
    println!(
        "\
yoi-server import-sqlite

Usage:
  yoi-server import-sqlite (--source <PATH> | --archive <PATH>) --postgres-catalog <PATH> [--verify-only]

  Offline SQLite v157 to PostgreSQL catalog v33 (Unix sockets only).
  Stop both Servers and all other writers through verification. Keep the original
  and all its sidecars intact; file checks cannot detect a WAL removed before capture.
  --source <PATH>           Linux: original SQLite DB. Committed WAL is captured in
                            private temporary storage without SQLite opening the original.
                            Run as the source file owner (no-atime reads).
  --archive <PATH>          Standalone, sealed DELETE-journal backup (no sidecars).
  --postgres-catalog <PATH> Same product TOML as serve (socket_dir, port, database,
                            user, catalog_id). Requires an owned dedicated empty DB.
  --verify-only             Compare an existing target without importing. For Drive,
                            an exact match can complete the saved Host transfer.

  Example (after stopping every writer):
    yoi-server import-sqlite --source /data/yoi/server/server.db --postgres-catalog /config/catalog.toml
    yoi-server serve --postgres-catalog /config/catalog.toml --listen 127.0.0.1:8787

  The import includes independent verification. Do not use --initialize-empty-catalog
  at startup. No signing keys, native storage or Runtime data are moved. For an
  existing drive_data_root, use --source on the canonical original. The import
  fences legacy use and binds that physical root to this PostgreSQL destination;
  it leaves the original and all sidecars in place. Keep them and the Host
  transfer record intact. Stop or disable external writers without this fence.
  The dedicated PostgreSQL role must be able to execute
  pg_catalog.pg_control_system() for this Drive transfer and serving it.
  Configure the existing signing material where required.
  Ambiguous lifecycle acceptance, ambiguous WAL and unsupported source state
  still cause refusal. Imported pending Workdir removals retain their operation,
  attempt and exclusive hold. The Server will not execute or settle them.
  Unknown-origin pending removals in an upgraded catalog prevent startup.
  Keep the stopped source and the Runtime's original evidence for comparison.
  An exact retry only reports the receipt. Only the original authority with
  matching intent, materialization, attempt and provider evidence can resolve
  a pending operation; this command has no force-complete or redispatch option.
  If the COMMIT outcome is unknown, keep both Servers stopped and verify;
  do not retry the import blindly."
    );
}

fn print_skills_help() {
    println!(
        "yoi-server skills\n\nUsage:\n  yoi-server skills list --workspace <WORKSPACE_ID>\n  yoi-server skills lint --workspace <WORKSPACE_ID>\n  yoi-server skills show <NAME> --workspace <WORKSPACE_ID>\n\nDescription:\n  Reads the active Server DB virtual-config snapshot. Requires --postgres-catalog, or place --legacy-sqlite before the Skills subcommand. Catalog output is lightweight and omits imported Markdown content; detail output includes that content. allowed-tools and scripts are diagnostics only.\n\nOptions:\n      --workspace <WORKSPACE_ID>  Workspace id in the Server DB (required)\n      --postgres-catalog <PATH>  Read a current PostgreSQL catalog (no SQLite fallback)\n  -h, --help                      Print help"
    );
}

fn print_serve_help() {
    println!(
        "yoi-server serve\n\nUsage:\n  yoi-server serve (--postgres-catalog <PATH> | --legacy-sqlite) [OPTIONS]\n\nDescription:\n  Serves Workspaces recorded in the Yoi server DB. For an explicit legacy SQLite launch, place --legacy-sqlite immediately after serve. Host-level deployment settings are required at the explicit --config path or the Yoi config directory server.toml. Run init-config to create a template, then explicitly set browser.public_urls. Missing or invalid settings stop startup before opening the DB. Runtime bindings are loaded from the Server DB. Explicit PostgreSQL selection is limited to a local catalog. To attach one Runtime, set runtime_endpoint to its exact registered loopback address; signed Runtime Config reads alone do not attach it. drive_data_root selects an explicitly bound physical FeatureStorage root. Configure [browser] public_urls in the PostgreSQL catalog file to enable cookie-authenticated notification writes and WebSocket upgrades.\n\nOptions:\n      --listen <ADDR>     Listen address (default 127.0.0.1:8787)\n      --config <PATH>     Host-level Server config path (SQLite)\n      --postgres-catalog <PATH>  Explicit Unix-socket PostgreSQL catalog; requires loopback --listen\n      --initialize-empty-catalog  Initialize a dedicated empty PostgreSQL database once\n  -h, --help              Print help"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use yoi_workspace_server::hosts::merge_workspace_runtime_bindings;
    use yoi_workspace_server::store::{
        WorkspaceRuntimeAuthenticationMode, WorkspaceRuntimeBinding,
    };

    #[test]
    fn init_config_accepts_only_an_optional_explicit_path() {
        let args = |values: &[&str]| {
            values
                .iter()
                .map(|value| value.to_string())
                .collect::<Vec<_>>()
        };
        for input in [
            vec!["init-config", "--config", "custom/server.toml"],
            vec!["init-config", "--config=custom/server.toml"],
        ] {
            let Command::InitConfig { path } = parse_command(&args(&input)).unwrap() else {
                panic!("expected init-config")
            };
            assert_eq!(path, Some(PathBuf::from("custom/server.toml")));
        }
        assert!(matches!(
            parse_command(&args(&["init-config"])).unwrap(),
            Command::InitConfig { path: None }
        ));
        for input in [
            vec!["--config"],
            vec!["--config="],
            vec!["--config", ""],
            vec!["--listen", "127.0.0.1:8787"],
            vec!["server.toml"],
            vec!["--force"],
        ] {
            assert!(
                parse_init_config_options(&args(&input)).is_err(),
                "{input:?}"
            );
        }
    }

    #[test]
    fn init_config_creates_an_inactive_template_and_preserves_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.toml");
        run_init_config(Some(path.clone())).unwrap();
        let template = std::fs::read(&path).unwrap();
        assert!(ServerHostConfigFile::load_from_path(&path).is_err());
        assert!(run_init_config(Some(path.clone())).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), template);
    }

    #[test]
    fn removed_repository_local_commands_are_rejected() {
        for command in ["init", "config"] {
            let error = parse_command(&[command.to_string()]).unwrap_err();
            assert!(
                error.to_string().contains("unknown command"),
                "unexpected error for {command}: {error}"
            );
        }
    }

    #[test]
    fn parse_bootstrap_auth_requires_handle_and_accepts_host_setup_fields() {
        let command = parse_command(&[
            "bootstrap-auth".to_string(),
            "--legacy-sqlite".to_string(),
            "--handle=e2e-owner".to_string(),
            "--display-name".to_string(),
            "E2E Owner".to_string(),
            "--label".to_string(),
            "e2e setup".to_string(),
        ])
        .unwrap();
        let Command::BootstrapAuth(options) = command else {
            panic!("expected bootstrap-auth command");
        };
        assert_eq!(options.handle, "e2e-owner");
        assert_eq!(options.display_name.as_deref(), Some("E2E Owner"));
        assert_eq!(options.label.as_deref(), Some("e2e setup"));

        let error = parse_bootstrap_auth_options(&[]).unwrap_err();
        assert_eq!(error.to_string(), "bootstrap-auth requires --handle");
    }

    #[test]
    fn hosting_admin_cli_requires_explicit_creation_and_selects_database() {
        let args = |values: &[&str]| {
            values
                .iter()
                .map(|value| value.to_string())
                .collect::<Vec<_>>()
        };
        let Command::HostingAdmin(existing) = parse_command(&args(&[
            "hosting-admin",
            "--legacy-sqlite",
            "--handle",
            "known-user",
        ]))
        .unwrap() else {
            panic!("expected hosting admin")
        };
        assert!(!existing.create_user);
        assert!(existing.database.is_none());
        let Command::HostingAdmin(new) = parse_command(&args(&[
            "hosting-admin",
            "--legacy-sqlite",
            "--handle=new-admin",
            "--create-user",
            "--database=/tmp/isolated.db",
        ]))
        .unwrap() else {
            panic!("expected hosting admin")
        };
        assert!(new.create_user);
        assert_eq!(new.handle, "new-admin");
        assert_eq!(new.database, Some(PathBuf::from("/tmp/isolated.db")));
        for invalid in [
            vec![],
            vec!["--create-user"],
            vec!["--handle"],
            vec!["--handle="],
            vec!["--handle", "a", "--handle=b"],
            vec!["--handle", "a", "--database"],
            vec!["--handle", "a", "--database=first", "--database=second"],
            vec!["--handle", "a", "--create-user", "--create-user"],
            vec!["--handle", "a", "--token", "secret"],
        ] {
            assert!(
                parse_hosting_admin_options(&args(&invalid)).is_err(),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn import_sqlite_requires_exactly_one_input_and_product_catalog() {
        let args = |values: &[&str]| {
            values
                .iter()
                .map(|value| value.to_string())
                .collect::<Vec<_>>()
        };
        let Command::ImportSqlite(options) = parse_command(&args(&[
            "import-sqlite",
            "--verify-only",
            "--archive",
            "backup.db",
            "--postgres-catalog",
            "target.toml",
        ]))
        .unwrap() else {
            panic!("expected archive import options");
        };
        assert!(
            matches!(options.input, SqliteImportInput::Archive(path) if path == Path::new("backup.db"))
        );
        assert_eq!(options.postgres.path, PathBuf::from("target.toml"));
        assert!(!options.postgres.validation);
        assert!(options.verify_only);
        let Command::ImportSqlite(source) = parse_command(&args(&[
            "import-sqlite",
            "--source",
            "server.db",
            "--postgres-catalog",
            "target.toml",
        ]))
        .unwrap() else {
            panic!("expected stopped source import options");
        };
        assert!(
            matches!(source.input, SqliteImportInput::Source(path) if path == Path::new("server.db"))
        );
        assert!(!source.verify_only);
        for rejected in [
            &["import-sqlite"][..],
            &["import-sqlite", "--postgres-catalog", "catalog.toml"],
            &["import-sqlite", "--archive", "backup.db"],
            &[
                "import-sqlite",
                "--source",
                "server.db",
                "--archive",
                "backup.db",
                "--postgres-catalog",
                "c.toml",
            ],
            &[
                "import-sqlite",
                "--archive",
                "--postgres-catalog",
                "catalog.toml",
            ],
            &[
                "import-sqlite",
                "--archive",
                "a.db",
                "--archive",
                "b.db",
                "--postgres-catalog",
                "c.toml",
            ],
            &[
                "import-sqlite",
                "--archive",
                "a.db",
                "--catalog-validation",
                "c.toml",
            ],
            &[
                "import-sqlite",
                "--legacy-sqlite",
                "--archive",
                "a.db",
                "--postgres-catalog",
                "c.toml",
            ],
        ] {
            assert!(parse_command(&args(rejected)).is_err(), "{rejected:?}");
        }
    }

    #[test]
    fn parse_migrate_uses_the_shared_schema_path() {
        let command = parse_command(&[
            "migrate".to_string(),
            "--legacy-sqlite".to_string(),
            "--dry-run".to_string(),
            "--database=/tmp/server.db".to_string(),
        ])
        .unwrap();
        let Command::Migrate(options) = command else {
            panic!("expected migrate command");
        };
        assert!(options.dry_run);
        assert!(!options.help);
        assert_eq!(options.database, Some(PathBuf::from("/tmp/server.db")));
    }

    #[test]
    fn parse_migrate_rejects_unknown_options() {
        let error = parse_command(&["migrate".to_string(), "--apply-all".to_string()]).unwrap_err();
        assert_eq!(error.to_string(), "unknown migrate option `--apply-all`");
    }

    #[test]
    fn parse_skills_requires_server_workspace_id() {
        let error = parse_skills_command(&["list".to_string()]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "skills commands require --workspace <workspace-id>"
        );
        let command = parse_skills_command(&[
            "show".to_string(),
            "debug-rust".to_string(),
            "--workspace=workspace-a".to_string(),
        ])
        .unwrap();
        let Command::Skills(SkillsCommand::Show { options, name }) = command else {
            panic!("expected skills show command");
        };
        assert_eq!(options.workspace_id, "workspace-a");
        assert!(options.postgres.is_none());
        assert_eq!(name, "debug-rust");
    }

    #[test]
    fn parse_skills_accepts_one_explicit_product_catalog() {
        let args = |raw: &[&str]| raw.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        let command = parse_skills_command(&args(&[
            "lint",
            "--postgres-catalog=fixture.toml",
            "--workspace",
            "workspace-a",
        ]))
        .unwrap();
        let Command::Skills(SkillsCommand::Lint(options)) = command else {
            panic!("expected lint")
        };
        assert_eq!(
            options.postgres.unwrap().path,
            PathBuf::from("fixture.toml")
        );
        for extra in [
            vec!["--postgres-catalog"],
            vec!["--postgres-catalog="],
            vec!["--postgres-catalog=a", "--postgres-catalog=b"],
            vec!["--workspace=other"],
            vec!["--catalog-validation=a"],
        ] {
            let mut input = vec!["list", "--workspace=workspace-a"];
            input.extend(extra);
            assert!(parse_skills_command(&args(&input)).is_err(), "{input:?}");
        }
    }

    #[test]
    fn parse_serve_accepts_listen_and_host_config() {
        let args = vec![
            "--listen".to_string(),
            "127.0.0.1:0".to_string(),
            "--config=/etc/yoi/server.toml".to_string(),
        ];
        let options = parse_serve_options(&args).unwrap();
        assert_eq!(options.listen.unwrap(), "127.0.0.1:0".parse().unwrap());
        assert_eq!(
            options.config.unwrap(),
            PathBuf::from("/etc/yoi/server.toml")
        );
    }

    #[test]
    fn parse_serve_rejects_legacy_workspace_flag() {
        let temp = tempfile::tempdir().unwrap();
        let args = vec!["--workspace".to_string(), temp.path().display().to_string()];
        let error = parse_serve_options(&args).unwrap_err();
        assert_eq!(error.to_string(), "unknown serve option `--workspace`");
    }

    #[test]
    fn parse_serve_rejects_legacy_db_and_frontend_flags() {
        let error = parse_serve_options(&["--db=/tmp/yoi.db".to_string()]).unwrap_err();
        assert_eq!(error.to_string(), "unknown serve option `--db=/tmp/yoi.db`");
        let error = parse_serve_options(&["--frontend=/tmp/web".to_string()]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unknown serve option `--frontend=/tmp/web`"
        );
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sqlite_catalog_startup_observes_current_runtime_without_reviving_revoked_binding() {
        use axum::{Json, Router, http::HeaderMap, routing::get};
        use server_api::{RuntimeConnectionTestResponse, RuntimeConnectionTestStatus};
        use tokio::sync::oneshot;
        use worker_runtime::auth::RuntimeIdentityMaterial;

        let dir = tempfile::tempdir().unwrap();
        let database_path = dir.path().join("catalog.sqlite");
        let store = Arc::new(SqliteWorkspaceStore::open(&database_path).unwrap());
        let now = Utc::now().to_rfc3339();
        let owner = "account-catalog-startup";
        let user_id = "user-catalog-startup";
        let bearer = "catalog-startup-fixture-only";
        store
            .upsert_account(&AccountRecord {
                account_id: owner.into(),
                kind: "user".into(),
                handle: "startup-owner".into(),
                display_name: "Startup owner".into(),
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .unwrap();
        store
            .upsert_user(&UserRecord {
                user_id: user_id.into(),
                account_id: owner.into(),
                handle: "startup-owner".into(),
                display_name: "Startup owner".into(),
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .unwrap();
        store
            .create_api_token(&ApiTokenRecord {
                token_hash: yoi_workspace_server::auth::token_hash(bearer),
                token_id: "startup-token".into(),
                user_id: user_id.into(),
                label: "synthetic startup test".into(),
                created_at: now.clone(),
                expires_at: None,
                last_used_at: None,
                revoked_at: None,
            })
            .unwrap();
        let workspace = WorkspaceRecord {
            workspace_id: "workspace-catalog-startup".into(),
            owner_account_id: owner.into(),
            display_name: "Startup workspace".into(),
            state: "active".into(),
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        store.upsert_workspace(&workspace).await.unwrap();
        // Real pings need an active Workspace signing identity. The table seed
        // alone leaves that identity pending, so provision it in the temp catalog.
        use yoi_workspace_server::workspace_signing_identity::{
            FsWorkspaceSigningMaterialStore, WorkspaceSigningIdentityService,
            workspace_signing_material_root,
        };
        let materials =
            FsWorkspaceSigningMaterialStore::new(workspace_signing_material_root(&database_path));
        WorkspaceSigningIdentityService::new(store.clone(), Arc::new(materials))
            .provision_existing(&workspace.workspace_id, owner)
            .unwrap();

        let runtime = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let successor_endpoint = format!("http://{}", runtime.local_addr().unwrap());
        // A distinct held loopback port, with no HTTP service. A stale source
        // cannot accidentally receive the successor's successful ping.
        let retired = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let retired_endpoint = format!("http://{}", retired.local_addr().unwrap());
        let binding = |runtime_id: &str, base_url: String| WorkspaceRuntimeBinding {
            workspace_id: workspace.workspace_id.clone(),
            runtime_id: runtime_id.into(),
            display_name: runtime_id.into(),
            base_url,
            public_key: RuntimeIdentityMaterial::generate(runtime_id)
                .unwrap()
                .public_key,
            public_key_fingerprint: String::new(),
            binding_id: String::new(),
            authentication_mode: WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
            created_at: now.clone(),
            updated_at: now.clone(),
            revoked_at: None,
        };
        let (_, original) = store
            .put_workspace_runtime_binding_key(
                binding("runtime-startup", retired_endpoint.clone()),
                None,
                owner,
            )
            .unwrap();
        let (_, successor) = store
            .put_workspace_runtime_binding_key(
                binding("runtime-startup", successor_endpoint),
                Some(&original.binding_id),
                owner,
            )
            .unwrap();
        store
            .upsert_workspace_runtime_binding(binding("runtime-revoked", retired_endpoint), false)
            .unwrap();
        assert!(
            store
                .revoke_workspace_runtime_binding(&workspace.workspace_id, "runtime-revoked", &now)
                .unwrap()
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let host: ServerHostConfigFile = serde_json::from_value(serde_json::json!({
            "browser": { "public_urls": [origin] },
        }))
        .unwrap();
        let mut config =
            ResolvedWorkspaceBackendConfig::local_dev(dir.path(), workspace.clone(), &host)
                .unwrap()
                .with_backend_base_url(&origin)
                .server;
        config.database_path = database_path;
        config.data_root = dir.path().to_path_buf();

        let peer = Router::new().route(
            "/v1/ping",
            get(|headers: HeaderMap| async move {
                assert_eq!(headers["x-yoi-workspace-id"], "workspace-catalog-startup");
                assert!(headers.contains_key("authorization"));
                Json(serde_json::json!({
                    "runtime_id": "runtime-startup",
                    "protocol_version": worker_runtime::http_server::RUNTIME_HTTP_PROTOCOL_VERSION,
                }))
            }),
        );
        let (stop_peer, peer_shutdown) = oneshot::channel::<()>();
        let peer = tokio::spawn(async move {
            axum::serve(runtime, peer)
                .with_graceful_shutdown(async {
                    let _ = peer_shutdown.await;
                })
                .await
        });
        let (stop_catalog, catalog_shutdown) = oneshot::channel::<()>();
        let catalog = tokio::spawn(CatalogLaunch::workspace(config, store).serve(
            listener,
            async {
                let _ = catalog_shutdown.await;
            },
        ));
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .unwrap();
        let route = format!("{origin}/api/w/{}/runtimes", workspace.workspace_id);
        let list = client
            .get(&route)
            .bearer_auth(bearer)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<server_api::WorkspaceRuntimeListResponse>()
            .await
            .unwrap();
        let find = |id: &str| {
            list.items
                .iter()
                .find(|item| item.runtime.runtime_id == id)
                .unwrap()
        };
        let current = find("runtime-startup");
        assert_eq!(
            current.management.binding.as_ref().unwrap().binding_id,
            successor.binding_id
        );
        let inactive = find("runtime-revoked");
        assert_eq!(
            inactive.runtime.source.status,
            server_api::RuntimeSourceStatus::Reserved
        );
        assert!(
            inactive
                .management
                .binding
                .as_ref()
                .unwrap()
                .revoked_at
                .is_some()
        );
        assert!(!inactive.runtime.worker_creation_available);
        let live = client
            .post(format!("{route}/runtime-startup/connection-tests"))
            .bearer_auth(bearer)
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<RuntimeConnectionTestResponse>()
            .await
            .unwrap();
        assert_eq!(
            live.status,
            RuntimeConnectionTestStatus::Compatible,
            "{:?}",
            live.failure_kind
        );
        assert_eq!(live.binding_id, successor.binding_id);
        assert_ne!(live.binding_id, original.binding_id);
        let revoked = client
            .post(format!("{route}/runtime-revoked/connection-tests"))
            .bearer_auth(bearer)
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(revoked.status(), reqwest::StatusCode::CONFLICT);
        stop_catalog.send(()).unwrap();
        catalog.await.unwrap().unwrap();
        stop_peer.send(()).unwrap();
        peer.await.unwrap().unwrap();
    }

    #[test]
    fn runtime_startup_rejects_legacy_server_issuer_bindings() {
        let binding = WorkspaceRuntimeBinding {
            workspace_id: "workspace-a".to_owned(),
            runtime_id: "runtime-a".to_owned(),
            display_name: "Runtime A".to_owned(),
            base_url: "https://runtime.example.test".to_owned(),
            public_key: "unused".to_owned(),
            public_key_fingerprint: "unused".to_owned(),
            binding_id: "binding-test".to_owned(),
            authentication_mode: WorkspaceRuntimeAuthenticationMode::LegacyServerIssuer,
            created_at: "2026-09-01T00:00:00Z".to_owned(),
            updated_at: "2026-09-01T00:00:00Z".to_owned(),
            revoked_at: None,
        };
        let error = merge_workspace_runtime_bindings(&mut Vec::new(), [binding])
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "Runtime binding 'workspace-a:runtime-a' still uses removed legacy Server-issued authentication"
        );
    }

    #[test]
    fn runtime_startup_uses_non_strict_transport_for_literal_loopback_origin() {
        let binding = WorkspaceRuntimeBinding {
            workspace_id: "workspace-a".to_owned(),
            runtime_id: "arcadia".to_owned(),
            display_name: "Arcadia".to_owned(),
            base_url: "http://127.0.0.1:8788".to_owned(),
            public_key: "unused".to_owned(),
            public_key_fingerprint: "unused".to_owned(),
            binding_id: "binding-test".to_owned(),
            authentication_mode: WorkspaceRuntimeAuthenticationMode::WorkspaceIdentity,
            created_at: "2026-09-01T00:00:00Z".to_owned(),
            updated_at: "2026-09-01T00:00:00Z".to_owned(),
            revoked_at: None,
        };

        let mut sources = Vec::new();
        merge_workspace_runtime_bindings(&mut sources, [binding]).unwrap();
        let config = &sources[0];

        assert_eq!(config.base_url, "http://127.0.0.1:8788");
        assert!(!config.strict_public_egress);
    }

    #[test]
    fn parse_cli_rejects_removed_server_global_runtime_trust_commands() {
        for command in ["identity", "trust-runtime"] {
            let error = parse_command(&[command.to_owned()]).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("unknown command `{command}`"))
            );
        }
    }
}
