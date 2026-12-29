#[path = "worker_environment/response_loss.rs"]
mod response_loss;

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use reqwest::blocking::{Client, RequestBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{
    FixtureAllocation, HarnessError, Result, allocate_fixture, command_display, now_ms,
    product_target_dir, test_profile, workspace_root,
};

const STARTUP_WAIT: Duration = Duration::from_secs(15);
const EXIT_WAIT: Duration = Duration::from_secs(5);
const SETUP_WAIT: Duration = Duration::from_secs(15);
const HTTP_WAIT_STEP: Duration = Duration::from_millis(50);
const MAX_PROCESS_LOG_BYTES: usize = 256 * 1024;
const LOG_TRUNCATION_MARKER: &[u8] = b"\n<bounded log truncated>\n";
const MAX_COMMAND_OUTPUT_BYTES: usize = 64 * 1024;
static WORKER_ENV_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerBinaryRecord {
    pub name: String,
    pub path: PathBuf,
    pub sha256: String,
    pub provider: String,
    pub build_command: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerBinaryProviderInfo {
    pub workspace_root: PathBuf,
    pub profile: String,
    pub binaries: Vec<WorkerBinaryRecord>,
}

impl WorkerBinaryProviderInfo {
    pub fn binary(&self, name: &str) -> Result<PathBuf> {
        self.binaries
            .iter()
            .find(|record| record.name == name)
            .map(|record| record.path.clone())
            .ok_or_else(|| HarnessError::Protocol(format!("binary provider omitted {name}")))
    }
}

pub fn worker_binary_provider_info() -> Result<WorkerBinaryProviderInfo> {
    static INFO: OnceLock<std::result::Result<WorkerBinaryProviderInfo, String>> = OnceLock::new();
    match INFO.get_or_init(|| resolve_worker_binaries().map_err(|error| error.to_string())) {
        Ok(info) => Ok(info.clone()),
        Err(message) => Err(HarnessError::Protocol(message.clone())),
    }
}

fn resolve_worker_binaries() -> Result<WorkerBinaryProviderInfo> {
    let workspace_root = workspace_root()?;
    let profile = test_profile();
    let mut records = Vec::new();
    let yoi_override = resolve_override("YOI_E2E_BIN", &workspace_root)?;
    let server_override = resolve_override("YOI_E2E_SERVER_BIN", &workspace_root)?;
    let runtime_override = resolve_override("YOI_E2E_RUNTIME_BIN", &workspace_root)?;
    let mut build_command = None;
    if yoi_override.is_none() || server_override.is_none() || runtime_override.is_none() {
        let cargo = PathBuf::from(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        let mut args = vec![
            "build".to_string(),
            "-p".to_string(),
            "yoi".to_string(),
            "--bin".to_string(),
            "yoi".to_string(),
            "-p".to_string(),
            "yoi-workspace-server".to_string(),
            "--bin".to_string(),
            "yoi-server".to_string(),
            "-p".to_string(),
            "worker-runtime".to_string(),
            "--bin".to_string(),
            "yoi-runtime".to_string(),
            "--target-dir".to_string(),
            product_target_dir()?.to_string_lossy().into_owned(),
        ];
        if profile == "release" {
            args.push("--release".to_string());
        }
        let rendered = command_display(&cargo, &args);
        eprintln!("yoi-e2e worker binary provider=cargo-build command={rendered}");
        let output = Command::new(&cargo)
            .args(&args)
            .current_dir(&workspace_root)
            .output()?;
        if !output.status.success() {
            return Err(HarnessError::CommandFailed {
                program: cargo,
                args,
                status: output.status,
                stdout: bounded_text(&output.stdout, MAX_COMMAND_OUTPUT_BYTES),
                stderr: bounded_text(&output.stderr, MAX_COMMAND_OUTPUT_BYTES),
            });
        }
        build_command = Some(rendered);
    }

    let profile_dir = product_target_dir()?.join(&profile);
    let (yoi_path, yoi_provider, yoi_build) = match yoi_override {
        Some(path) => (path, "YOI_E2E_BIN".to_string(), None),
        None => (
            profile_dir.join(executable_name("yoi")),
            "cargo-build".to_string(),
            build_command.clone(),
        ),
    };
    records.push(binary_record("yoi", yoi_path, yoi_provider, yoi_build)?);
    let (server_path, server_provider, server_build) = match server_override {
        Some(path) => (path, "YOI_E2E_SERVER_BIN".to_string(), None),
        None => (
            profile_dir.join(executable_name("yoi-server")),
            "cargo-build".to_string(),
            build_command.clone(),
        ),
    };
    let (runtime_path, runtime_provider, runtime_build) = match runtime_override {
        Some(path) => (path, "YOI_E2E_RUNTIME_BIN".to_string(), None),
        None => (
            profile_dir.join(executable_name("yoi-runtime")),
            "cargo-build".to_string(),
            build_command,
        ),
    };
    records.push(binary_record(
        "yoi-server",
        server_path,
        server_provider,
        server_build,
    )?);
    records.push(binary_record(
        "yoi-runtime",
        runtime_path,
        runtime_provider,
        runtime_build,
    )?);

    let info = WorkerBinaryProviderInfo {
        workspace_root: workspace_root.clone(),
        profile,
        binaries: records,
    };
    let artifact_dir = workspace_root.join("target/e2e-artifacts");
    fs::create_dir_all(&artifact_dir)?;
    fs::write(
        artifact_dir.join("worker-binary-provider.json"),
        serde_json::to_vec_pretty(&info)?,
    )?;
    Ok(info)
}

fn resolve_override(name: &str, workspace_root: &Path) -> Result<Option<PathBuf>> {
    let Some(path) = std::env::var_os(name) else {
        return Ok(None);
    };
    let path = PathBuf::from(path);
    let path = if path.is_absolute() {
        path
    } else {
        workspace_root.join(path)
    };
    if !path.is_file() {
        return Err(HarnessError::MissingBinary(path));
    }
    Ok(Some(path))
}

fn binary_record(
    name: &str,
    path: PathBuf,
    provider: String,
    build_command: Option<String>,
) -> Result<WorkerBinaryRecord> {
    if !path.is_file() {
        return Err(HarnessError::MissingBinary(path));
    }
    let bytes = fs::read(&path)?;
    let digest = Sha256::digest(bytes);
    Ok(WorkerBinaryRecord {
        name: name.to_string(),
        path,
        sha256: format!(
            "sha256:{}",
            digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        ),
        provider,
        build_command,
    })
}

fn executable_name(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum WorkerProcessShutdownOutcome {
    #[default]
    NotStarted,
    Succeeded,
    Failed {
        error: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerEnvironmentCleanupReport {
    pub fixture_root: PathBuf,
    pub artifacts_dir: PathBuf,
    pub cleanup_attempted: bool,
    pub cleanup_success: bool,
    pub fixture_root_exists_after: bool,
    pub cleanup_error: Option<String>,
    pub runtime_shutdown: WorkerProcessShutdownOutcome,
    pub server_shutdown: WorkerProcessShutdownOutcome,
    pub root_cleanup_success: bool,
    pub root_cleanup_error: Option<String>,
    pub report_path: PathBuf,
}

/// 隔離したHOME／XDG領域と実Backend／Runtime subprocessを所有するfixture。
///
/// HTTP clientはproxyとredirectを使わず、テスト対象の接続先を明示する。
/// 終了時に所有processと一時領域を片付け、artifactとcleanup結果を残す。
#[derive(Debug)]
pub struct WorkerE2eEnvironment {
    temp_root: Option<tempfile::TempDir>,
    pub root: PathBuf,
    pub home: PathBuf,
    pub xdg_data_home: PathBuf,
    pub xdg_state_home: PathBuf,
    pub xdg_config_home: PathBuf,
    pub xdg_runtime_dir: PathBuf,
    pub server_data_dir: PathBuf,
    pub runtime_data_dir: PathBuf,
    pub server_config: PathBuf,
    pub artifacts_dir: PathBuf,
    pub workspace_id: Option<String>,
    pub runtime_id: String,
    pub account_handle: String,
    pub server_url: Option<String>,
    pub runtime_url: Option<String>,
    server: Option<ManagedProcess>,
    runtime: Option<ManagedProcess>,
    command_host_environment: Option<(std::ffi::OsString, std::ffi::OsString)>,
    server_debug_targets: Vec<String>,
    server_diagnostic_file_deadline: Option<Instant>,
    runtime_diagnostics: Option<(Vec<String>, Instant)>,
    runtime_shutdown: WorkerProcessShutdownOutcome,
    server_shutdown: WorkerProcessShutdownOutcome,
    shutdown_error: Option<String>,
    runtime_public_identity: Option<Value>,
    access_token: Option<String>,
    client: Client,
    binaries: WorkerBinaryProviderInfo,
    // Explicit acquisition only; ordinary E2E never inherits model credentials.
    #[cfg(feature = "fixture-support")]
    acquisition_codex_home: Option<PathBuf>,
    #[cfg(feature = "restore-checkpoints")]
    restore_checkpoint_config: Option<PathBuf>,
}

impl WorkerE2eEnvironment {
    pub fn new() -> Result<Self> {
        let allocation = allocate_fixture("worker")?;
        Self::from_allocation(allocation)
    }

    fn from_allocation(allocation: FixtureAllocation) -> Result<Self> {
        let unique = format!(
            "{}-{}-{}",
            std::process::id(),
            now_ms(),
            WORKER_ENV_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let server_data_dir = allocation.xdg_data_home.join("yoi/server");
        let runtime_data_dir = allocation.root.join("runtime-data");
        assert_absent_or_empty(&server_data_dir, "Server data directory")?;
        assert_absent_or_empty(&runtime_data_dir, "Runtime data directory")?;
        let server_config = allocation.xdg_config_home.join("yoi/server.toml");
        if let Some(parent) = server_config.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(
            &server_config,
            "[browser]\npublic_urls = [\"http://localhost:5173\"]\n",
        )?;
        let binaries = worker_binary_provider_info()?;
        fs::write(
            allocation.artifacts_dir.join("binary-provider.json"),
            serde_json::to_vec_pretty(&binaries)?,
        )?;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(1))
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(|error| HarnessError::Protocol(format!("build E2E HTTP client: {error}")))?;
        let environment = Self {
            temp_root: Some(allocation.temp_root),
            root: allocation.root,
            home: allocation.home,
            xdg_data_home: allocation.xdg_data_home,
            xdg_state_home: allocation.xdg_state_home,
            xdg_config_home: allocation.xdg_config_home,
            xdg_runtime_dir: allocation.xdg_runtime_dir,
            server_data_dir,
            runtime_data_dir,
            server_config,
            artifacts_dir: allocation.artifacts_dir,
            workspace_id: None,
            runtime_id: format!("runtime-{unique}"),
            account_handle: format!("e2e-{}-{}", std::process::id(), unique.replace('-', "")),
            server_url: None,
            runtime_url: None,
            server: None,
            runtime: None,
            command_host_environment: None,
            server_debug_targets: Vec::new(),
            server_diagnostic_file_deadline: None,
            runtime_diagnostics: None,
            runtime_shutdown: WorkerProcessShutdownOutcome::NotStarted,
            server_shutdown: WorkerProcessShutdownOutcome::NotStarted,
            shutdown_error: None,
            runtime_public_identity: None,
            access_token: None,
            client,
            binaries,
            #[cfg(feature = "fixture-support")]
            acquisition_codex_home: None,
            #[cfg(feature = "restore-checkpoints")]
            restore_checkpoint_config: None,
        };
        // 通常のrestart／toolシナリオは隔離方式ではなくcommandの再送・副作用を検証する。
        // user managerを前提にせず、fixture所有の設定で明示的にunconfinedを選ぶ。
        environment.write_command_host_config("isolation = \"unconfined\"\n")?;
        environment.write_metadata("created")?;
        Ok(environment)
    }

    /// Select the separately built test-enabled Runtime for this environment
    /// only. The checkpoint file must already belong to its isolated root.
    #[cfg(feature = "restore-checkpoints")]
    pub fn use_checkpoint_runtime(&mut self, binary: PathBuf, config: &Path) -> Result<()> {
        if self.runtime.is_some() || self.server.is_some() {
            return Err(HarnessError::Protocol(
                "checkpoint selection requires an unstarted environment".into(),
            ));
        }
        let config = config.canonicalize()?;
        if !config.starts_with(self.root.canonicalize()?) || !config.is_file() {
            return Err(HarnessError::Protocol(
                "checkpoint config is outside the owned environment".into(),
            ));
        }
        let record = binary_record(
            "yoi-runtime",
            binary.canonicalize()?,
            "restore-checkpoints-opt-in".into(),
            None,
        )?;
        let runtime = self
            .binaries
            .binaries
            .iter_mut()
            .find(|record| record.name == "yoi-runtime")
            .ok_or_else(|| HarnessError::Protocol("missing Runtime binary record".into()))?;
        *runtime = record;
        self.restore_checkpoint_config = Some(config);
        fs::write(
            self.artifacts_dir.join("binary-provider.json"),
            serde_json::to_vec_pretty(&self.binaries)?,
        )?;
        Ok(())
    }

    /// Opt into a live model only for explicit fixture acquisition. The caller
    /// authorizes this credential directory (including provider token refresh).
    /// It is not copied into the environment or its diagnostic artifacts.
    #[cfg(feature = "fixture-support")]
    pub fn use_acquisition_codex_home(&mut self, home: &Path) -> Result<()> {
        if self.runtime.is_some() {
            return Err(HarnessError::Protocol("Runtime is already running".into()));
        }
        let home = home.canonicalize()?;
        if !home.join("auth.json").is_file() {
            return Err(HarnessError::Protocol("Codex auth.json is required".into()));
        }
        self.acquisition_codex_home = Some(home);
        Ok(())
    }

    pub fn start(&mut self) -> Result<()> {
        self.start_backend()?;
        self.start_runtime()
    }

    /// 空のDBでBackendだけを起動し、Account／Workspaceは作成しない。
    pub fn start_empty_backend(&mut self) -> Result<()> {
        assert_absent_or_empty(&self.server_data_dir, "Server data directory")?;
        assert_absent_or_empty(&self.runtime_data_dir, "Runtime data directory")?;
        self.start_server_process()
    }

    /// Restart only the Server on the same endpoint; any owned Remote Runtime stays alive.
    pub fn restart_backend(&mut self) -> Result<()> {
        if self.server.is_none() {
            return Err(HarnessError::Protocol(
                "Backend restart requires a running Server".to_string(),
            ));
        }
        // Saved Worker reconstruction binds its original Workspace API URL.
        // Reuse this fixture's owned endpoint after reap, never a newly chosen port.
        let listen = format!("127.0.0.1:{}", self.server_port()?);
        shutdown_process(&mut self.server, &mut self.server_shutdown);
        if let WorkerProcessShutdownOutcome::Failed { error } = &self.server_shutdown {
            return Err(HarnessError::Protocol(error.clone()));
        }
        self.server_url = None;
        self.start_server_process_at(&listen)
    }

    /// host CLIだけで管理者を明示設定する。初回bearerはartifactへ保存しない。
    pub fn setup_hosting_admin(&self, handle: &str, create_user: bool) -> Result<Value> {
        let binary = self.binaries.binary("yoi-server")?;
        let mut args = vec!["hosting-admin", "--legacy-sqlite", "--handle", handle];
        if create_user {
            args.push("--create-user");
        }
        let output = self.run_command(&binary, &args, true)?;
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    /// 旧host bootstrap CLIは一般userを作る。認証情報はartifactへ保存しない。
    pub fn bootstrap_auth_user(&self, handle: &str) -> Result<Value> {
        let binary = self.binaries.binary("yoi-server")?;
        let output = self.run_command(
            &binary,
            &["bootstrap-auth", "--legacy-sqlite", "--handle", handle],
            true,
        )?;
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    /// Select explicit target-only DEBUG directives for the owned Server child.
    /// Parent environment, credentials and other product processes stay isolated.
    pub fn set_server_debug_targets(&mut self, targets: &[&str]) -> Result<()> {
        if self.server.is_some()
            || (targets.is_empty() && self.server_diagnostic_file_deadline.is_some())
            || targets.len() > 8
            || targets.iter().any(|target| {
                target.is_empty()
                    || target.len() > 128
                    || !target
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_:-.".contains(&byte))
            })
        {
            return Err(HarnessError::Protocol(
                "invalid or late Server logging selection".into(),
            ));
        }
        self.server_debug_targets = targets.iter().map(|target| (*target).to_owned()).collect();
        Ok(())
    }

    /// Stream diagnostic Server files until the finite trial deadline, while
    /// retaining ordinary bounded memory. Disk pressure or I/O failure stops the
    /// owned child and fails capture rather than silently discarding later logs.
    /// Streaming requires Linux pidfd support; unsupported hosts refuse safely.
    pub fn stream_server_diagnostic_files_until(&mut self, deadline: Instant) -> Result<()> {
        if self.server.is_some()
            || self.server_debug_targets.is_empty()
            || deadline <= Instant::now()
        {
            return Err(HarnessError::Protocol(
                "invalid or late diagnostic file deadline".into(),
            ));
        }
        self.server_diagnostic_file_deadline = Some(deadline);
        Ok(())
    }

    /// Opt the owned Remote Runtime process into bounded-memory diagnostic streaming.
    /// CLI/setup children keep ordinary capture and never inherit these directives.
    pub fn stream_runtime_diagnostics_until(
        &mut self,
        targets: &[&str],
        deadline: Instant,
    ) -> Result<()> {
        if self.runtime.is_some()
            || targets.is_empty()
            || targets.len() > 8
            || deadline <= Instant::now()
            || targets.iter().any(|target| {
                target.is_empty()
                    || target.len() > 128
                    || !target
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_:-.".contains(&byte))
            })
        {
            return Err(HarnessError::Protocol(
                "invalid or late Runtime diagnostics".into(),
            ));
        }
        self.runtime_diagnostics =
            Some((targets.iter().map(|s| (*s).to_owned()).collect(), deadline));
        Ok(())
    }

    fn runtime_capture_limits(&self) -> CaptureLimits {
        CaptureLimits {
            memory: MAX_PROCESS_LOG_BYTES,
            file: self.runtime_diagnostics.as_ref().map_or(
                FileCapture::Bounded(MAX_PROCESS_LOG_BYTES),
                |(_, deadline)| FileCapture::DiagnosticUntil(*deadline),
            ),
        }
    }

    fn runtime_server_command(&self, binary: &Path) -> Command {
        let mut command = self.runtime_command(binary);
        if let Some((targets, _)) = &self.runtime_diagnostics {
            let filter = std::iter::once("warn".to_string())
                .chain(targets.iter().map(|t| format!("{t}=debug")))
                .collect::<Vec<_>>()
                .join(",");
            command.env("RUST_LOG", filter);
        }
        command
    }

    fn server_capture_limits(&self) -> CaptureLimits {
        CaptureLimits {
            memory: MAX_PROCESS_LOG_BYTES,
            file: self
                .server_diagnostic_file_deadline
                .map_or(FileCapture::Bounded(MAX_PROCESS_LOG_BYTES), |deadline| {
                    FileCapture::DiagnosticUntil(deadline)
                }),
        }
    }

    fn server_command(&self, binary: &Path) -> Command {
        let mut command = self.isolated_command(binary);
        if !self.server_debug_targets.is_empty() {
            let filter = std::iter::once("warn".to_string())
                .chain(
                    self.server_debug_targets
                        .iter()
                        .map(|target| format!("{target}=debug")),
                )
                .collect::<Vec<_>>()
                .join(",");
            command.env("RUST_LOG", filter);
        }
        command
    }

    fn start_server_process(&mut self) -> Result<()> {
        self.start_server_process_at("127.0.0.1:0")
    }

    fn start_server_process_at(&mut self, listen: &str) -> Result<()> {
        if self.server.is_some() {
            return Err(HarnessError::Protocol(
                "Server is already running".to_string(),
            ));
        }
        let started = Instant::now();
        let server_binary = self.binaries.binary("yoi-server")?;
        let mut command = self.server_command(&server_binary);
        command.args([
            "serve",
            "--legacy-sqlite",
            "--listen",
            listen,
            "--config",
            self.server_config.to_string_lossy().as_ref(),
        ]);
        let server = ManagedProcess::spawn_captured(
            "server",
            command,
            Some(self.artifacts_dir.join("server.stdout.log")),
            Some(self.artifacts_dir.join("server.stderr.log")),
            self.server_capture_limits(),
        )?;
        let server_addr = server.wait_for_address("on http://", STARTUP_WAIT)?;
        let listening = started.elapsed();
        let server_url = format!("http://{server_addr}");
        self.server = Some(server);
        self.server_url = Some(server_url.clone());
        self.wait_for_server_health(&server_url)?;
        let healthy = started.elapsed();
        self.write_metadata("empty-backend-running")?;
        fs::write(
            self.artifacts_dir.join("server-startup-timing.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "spawn_to_listen_ns": listening.as_nanos(),
                "health_check_ns": (healthy - listening).as_nanos(),
                "metadata_ns": (started.elapsed() - healthy).as_nanos(),
            }))?,
        )?;
        Ok(())
    }

    /// Start a store populated by the Backend's typed test-support API. The seed
    /// supplies fixed catalog IDs, but the bearer must be freshly issued for this
    /// environment. No database mutation or fixture credential import occurs here.
    pub fn start_seeded_backend(
        &mut self,
        workspace_id: String,
        runtime_id: String,
        access_token: String,
    ) -> Result<()> {
        if self.server.is_some() || self.runtime.is_some() || self.workspace_id.is_some() {
            return Err(HarnessError::Protocol(
                "fixture seed requires an unstarted environment".into(),
            ));
        }
        if workspace_id.is_empty() || runtime_id.is_empty() || access_token.is_empty() {
            return Err(HarnessError::Protocol(
                "fixture seed omitted an identity or fresh bearer".into(),
            ));
        }
        if !self.server_data_dir.join("server.db").is_file() {
            return Err(HarnessError::Protocol(
                "typed Backend seed has not created server.db".into(),
            ));
        }
        if self.runtime_public_identity.is_some() {
            if self.runtime_id != runtime_id {
                return Err(HarnessError::Protocol(
                    "seeded Runtime ID differs from initialized identity".into(),
                ));
            }
        } else {
            assert_absent_or_empty(&self.runtime_data_dir, "Runtime data directory")?;
        }
        self.workspace_id = Some(workspace_id);
        self.runtime_id = runtime_id;
        self.access_token = Some(access_token);
        self.start_server_process()?;
        let started = Instant::now();
        self.export_workspace_public_identity()?;
        let exported = started.elapsed();
        self.write_metadata("seeded-backend-running")?;
        fs::write(
            self.artifacts_dir.join("seeded-identity-timing.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "public_identity_export_ns": exported.as_nanos(),
                "metadata_ns": (started.elapsed() - exported).as_nanos(),
            }))?,
        )?;
        Ok(())
    }

    pub fn start_backend(&mut self) -> Result<()> {
        self.start_empty_backend()?;
        let server_binary = self.binaries.binary("yoi-server")?;
        let server_url = self.required_server_url()?.to_string();
        let bootstrap = self.run_command(
            &server_binary,
            &[
                "bootstrap-auth",
                "--legacy-sqlite",
                "--handle",
                &self.account_handle,
                "--display-name",
                "Yoi Worker E2E",
                "--label",
                "worker-e2e-bootstrap",
            ],
            true,
        )?;
        let bootstrap: Value = serde_json::from_slice(&bootstrap.stdout)?;
        self.access_token = bootstrap
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if self.access_token.is_none() {
            return Err(HarnessError::Protocol(
                "bootstrap-auth omitted access_token".to_string(),
            ));
        }

        let created = self.request_json(
            self.client
                .post(format!("{server_url}/api/workspaces"))
                .timeout(STARTUP_WAIT)
                .json(&serde_json::json!({
                    "operation_key": format!("worker-e2e-{}", self.runtime_id),
                    "display_name": format!("Worker E2E {}", self.runtime_id),
                    "repository": {
                        "repository_key": "fixture",
                        "uri": "https://example.invalid/yoi-e2e.git",
                        "default_ref": "develop"
                    }
                })),
            "create Workspace",
        )?;
        let workspace_id = json_string(&created, "/workspace/workspace_id")?;
        self.workspace_id = Some(workspace_id);
        self.export_workspace_public_identity()?;
        self.write_metadata("backend-running")?;
        Ok(())
    }

    fn export_workspace_public_identity(&self) -> Result<()> {
        let server_url = self.required_server_url()?;
        let workspace_id = self.required_workspace_id()?;
        let identity = self.request_json(
            self.client.get(format!(
                "{server_url}/api/w/{workspace_id}/settings/signing-identity"
            )),
            "read Workspace signing identity",
        )?;
        let public_bundle = identity.get("public_bundle").cloned().ok_or_else(|| {
            HarnessError::Protocol("Workspace public bundle is absent".to_string())
        })?;
        let bundle_path = self.root.join("workspace-public-identity.json");
        fs::write(&bundle_path, serde_json::to_vec_pretty(&public_bundle)?)?;
        Ok(())
    }

    fn start_runtime(&mut self) -> Result<()> {
        self.start_runtime_with_seed(|_| Ok(()))?;
        self.assert_connected_and_empty()
    }

    /// Generate fresh keys before offline Backend registration when fixed IDs are
    /// required. Returns only the public bundle; no fixture keys are accepted.
    pub fn initialize_runtime_identity(&mut self, runtime_id: String) -> Result<Value> {
        if self.runtime_public_identity.is_some() || self.runtime.is_some() {
            return Err(HarnessError::Protocol(
                "Runtime identity is already initialized".into(),
            ));
        }
        assert_absent_or_empty(&self.runtime_data_dir, "Runtime data directory")?;
        self.runtime_id = runtime_id;
        let binary = self.binaries.binary("yoi-runtime")?;
        self.run_command(
            &binary,
            &[
                "identity",
                "init",
                "--runtime-id",
                &self.runtime_id,
                "--fs-root",
                self.runtime_data_dir.to_string_lossy().as_ref(),
            ],
            false,
        )?;
        let identity = self.run_command(
            &binary,
            &[
                "identity",
                "show",
                "--json",
                "--fs-root",
                self.runtime_data_dir.to_string_lossy().as_ref(),
            ],
            false,
        )?;
        let identity: Value = serde_json::from_slice(&identity.stdout)?;
        self.runtime_public_identity = Some(identity.clone());
        Ok(identity)
    }

    /// Initialize fresh Runtime keys/trust, then invoke the typed Runtime seed
    /// before starting its process. The actual Backend URL is now available.
    pub fn start_runtime_with_seed(
        &mut self,
        seed: impl FnOnce(&Self) -> Result<()>,
    ) -> Result<()> {
        if self.runtime.is_some() {
            return Err(HarnessError::Protocol("Runtime is already running".into()));
        }
        if self.runtime_public_identity.is_none() {
            self.initialize_runtime_identity(self.runtime_id.clone())?;
        }
        let bundle_path = self.root.join("workspace-public-identity.json");
        let workspace_id = self.required_workspace_id()?.to_string();
        let runtime_binary = self.binaries.binary("yoi-runtime")?;
        self.run_command(
            &runtime_binary,
            &[
                "trust-workspace",
                "add",
                "--bundle",
                bundle_path.to_string_lossy().as_ref(),
                "--fs-root",
                self.runtime_data_dir.to_string_lossy().as_ref(),
            ],
            false,
        )?;

        let enrollment = self.run_command(
            &runtime_binary,
            &[
                "trust-workspace",
                "show",
                "--workspace-id",
                &workspace_id,
                "--fs-root",
                self.runtime_data_dir.to_string_lossy().as_ref(),
            ],
            false,
        )?;
        let enrollment: Value = serde_json::from_slice(&enrollment.stdout)?;
        if json_string(&enrollment, "/trust_id")?.is_empty()
            || enrollment.get("workspace_id").and_then(Value::as_str) != Some(workspace_id.as_str())
            || enrollment.get("state").and_then(Value::as_str) != Some("active")
        {
            return Err(HarnessError::Protocol(
                "Runtime did not retain active trust for the fixture Workspace".to_string(),
            ));
        }

        seed(self)?;
        self.write_metadata("runtime-seeded")?;
        self.start_runtime_process()
    }

    /// enrollment自身のowner承認を通すため、trust追加・Backend登録は行わない。
    pub fn start_runtime_for_enrollment(&mut self) -> Result<()> {
        if self.runtime_public_identity.is_none() {
            self.initialize_runtime_identity(self.runtime_id.clone())?;
        }
        self.spawn_runtime_process_at("127.0.0.1:0")
    }

    /// CLIが保存したtrust snapshotを同じendpointで読み直す。bindingは変更しない。
    pub fn restart_runtime_for_enrollment(&mut self) -> Result<()> {
        let listen = format!("127.0.0.1:{}", self.runtime_port()?);
        self.crash_runtime()?;
        self.spawn_runtime_process_at(&listen)
    }

    fn start_runtime_process(&mut self) -> Result<()> {
        self.spawn_runtime_process_at("127.0.0.1:0")?;
        self.register_runtime_endpoint()
    }

    fn spawn_runtime_process_at(&mut self, listen: &str) -> Result<()> {
        if self.runtime.is_some() {
            return Err(HarnessError::Protocol("Runtime is already running".into()));
        }
        let runtime_binary = self.binaries.binary("yoi-runtime")?;
        if self.runtime_public_identity.is_none() {
            return Err(HarnessError::Protocol(
                "Runtime identity is not initialized".into(),
            ));
        }
        let mut command = self.runtime_server_command(&runtime_binary);
        command.args([
            "--bind",
            listen,
            "--display-name",
            &format!("E2E {}", self.runtime_id),
            "--store",
            "fs",
            "--fs-root",
            self.runtime_data_dir.to_string_lossy().as_ref(),
        ]);
        #[cfg(feature = "restore-checkpoints")]
        if let Some(config) = self.restore_checkpoint_config.take() {
            command.arg("--test-restore-checkpoint").arg(config);
        }
        let runtime = ManagedProcess::spawn_captured(
            "runtime",
            command,
            Some(self.artifacts_dir.join("runtime.stdout.log")),
            Some(self.artifacts_dir.join("runtime.stderr.log")),
            self.runtime_capture_limits(),
        )?;
        let runtime_addr = runtime.wait_for_address("listening on ", STARTUP_WAIT)?;
        let runtime_url = format!("http://{runtime_addr}");
        self.runtime = Some(runtime);
        self.runtime_url = Some(runtime_url);
        self.write_metadata("runtime-listening")?;
        Ok(())
    }

    fn register_runtime_endpoint(&self) -> Result<()> {
        let runtime_identity = self
            .runtime_public_identity
            .as_ref()
            .ok_or_else(|| HarnessError::Protocol("Runtime identity is not initialized".into()))?;
        let runtime_url = self
            .runtime_url
            .as_ref()
            .ok_or_else(|| HarnessError::Protocol("Runtime is not started".into()))?;
        let server_url = self.required_server_url()?;
        let workspace_id = self.required_workspace_id()?;
        let registered = self.request_json(
            self.client
                .get(format!("{server_url}/api/w/{workspace_id}/runtimes")),
            "observe Runtime registration before endpoint update",
        )?;
        let expected_binding_id = registered
            .get("items")
            .and_then(Value::as_array)
            .and_then(|items| {
                items.iter().find(|item| {
                    item.get("runtime_id").and_then(Value::as_str) == Some(self.runtime_id.as_str())
                })
            })
            .and_then(|item| item.pointer("/management/binding/binding_id"))
            .cloned();
        self.request_json(
            self.client
                .post(format!("{server_url}/api/w/{workspace_id}/runtimes"))
                .json(&serde_json::json!({
                    "public_bundle": runtime_identity,
                    "display_name": format!("E2E {}", self.runtime_id),
                    "endpoint": runtime_url,
                    "expected_binding_id": expected_binding_id,
                })),
            "register Runtime",
        )?;
        self.assert_connected()?;
        self.write_metadata("running")?;
        Ok(())
    }

    /// Kill/reap only the Runtime child owned by this environment, retaining roots
    /// and identities. Restart neither seeds storage nor rotates restore requests.
    pub fn crash_and_restart_runtime(&mut self) -> Result<()> {
        self.crash_runtime()?;
        self.start_runtime_process()
    }

    /// Leave the owned Runtime reaped and offline for read-only canonical crash
    /// inspection before restart. No root, identity or request is recreated.
    pub fn crash_runtime(&mut self) -> Result<()> {
        let runtime = self
            .runtime
            .as_mut()
            .ok_or_else(|| HarnessError::Protocol("Runtime is not running".into()))?;
        let pid = runtime.id();
        let status = runtime.kill_and_reap(EXIT_WAIT)?;
        runtime.join_readers_until(Instant::now() + EXIT_WAIT)?;
        fs::write(
            self.artifacts_dir.join("runtime-crash.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "owned_pid": pid, "reaped": true, "exit_status": status.to_string(),
                "same_runtime_id": self.runtime_id,
            }))?,
        )?;
        self.runtime.take();
        for stream in ["stdout", "stderr"] {
            fs::rename(
                self.artifacts_dir.join(format!("runtime.{stream}.log")),
                self.artifacts_dir
                    .join(format!("runtime-before-crash.{stream}.log")),
            )?;
        }
        self.runtime_url = None;
        self.runtime_shutdown = WorkerProcessShutdownOutcome::NotStarted;
        Ok(())
    }

    /// Restart the previously initialized identity without seed or checkpoint flags.
    #[cfg(feature = "restore-checkpoints")]
    pub fn restart_runtime_after_crash(&mut self) -> Result<()> {
        if self.runtime.is_some() || self.runtime_public_identity.is_none() {
            return Err(HarnessError::Protocol(
                "Runtime is not an offline initialized child".into(),
            ));
        }
        self.start_runtime_process()
    }

    pub fn assert_connected(&self) -> Result<()> {
        let server_url = self.required_server_url()?;
        let workspace_id = self.required_workspace_id()?;
        // connection testは実署名要求。保存済みの接続flagを認証成功の代わりにしない。
        let connection = self.request_json(
            self.client.post(format!(
                "{server_url}/api/w/{workspace_id}/runtimes/{}/connection-tests",
                self.runtime_id
            )),
            "verify Runtime connection",
        )?;
        require_compatible_connection(&connection)?;
        let binding_id = json_string(&connection, "/binding_id")?;
        let runtimes = self.request_json(
            self.client
                .get(format!("{server_url}/api/w/{workspace_id}/runtimes")),
            "list Runtimes",
        )?;
        require_registered_runtime(&runtimes, &self.runtime_id, &binding_id)
    }

    pub fn list_workers(&self) -> Result<Value> {
        let server_url = self.required_server_url()?;
        let workspace_id = self.required_workspace_id()?;
        self.request_json(
            self.client
                .get(format!("{server_url}/api/w/{workspace_id}/workers")),
            "list Workers",
        )
    }

    pub fn assert_connected_and_empty(&self) -> Result<()> {
        self.assert_connected()?;
        let workers = self.list_workers()?;
        require_empty_worker_list(&workers)
    }

    fn worker_url(&self, worker_id: &str, suffix: &str) -> Result<String> {
        let mut url = reqwest::Url::parse(self.required_server_url()?)
            .map_err(|error| HarnessError::Protocol(format!("invalid Server URL: {error}")))?;
        url.path_segments_mut()
            .map_err(|_| HarnessError::Protocol("Server URL has no path segments".into()))?
            .extend([
                "api",
                "w",
                self.required_workspace_id()?,
                "runtimes",
                &self.runtime_id,
                "workers",
                worker_id,
            ]);
        if !suffix.is_empty() {
            url.path_segments_mut().unwrap().extend(suffix.split('/'));
        }
        Ok(url.into())
    }

    pub fn worker_detail(&self, worker_id: &str) -> Result<Value> {
        self.request_json(
            self.client.get(self.worker_url(worker_id, "")?),
            "read Worker detail",
        )
    }

    /// Exactly one restore submission. No retries, replacement token or new intent.
    pub fn restore_worker(
        &self,
        worker_id: &str,
        request_id: &str,
        expected_observation_token: &str,
    ) -> Result<Value> {
        self.request_json(
            self.client
                .post(self.worker_url(worker_id, "restore")?)
                .timeout(STARTUP_WAIT)
                .json(&serde_json::json!({
                    "request_id": request_id,
                    "expected_observation_token": expected_observation_token,
                })),
            "restore Worker",
        )
    }

    /// Build one authenticated call that may run in a scoped test thread while
    /// the owner observes a checkpoint. The HTTP request deadline bounds joining
    /// that thread even on test failure; credentials never enter artifacts.
    #[cfg(feature = "restore-checkpoints")]
    pub fn pending_restore_call(
        &self,
        worker_id: &str,
        request_id: &str,
        expected_observation_token: &str,
    ) -> Result<impl FnOnce() -> Result<Value> + Send + 'static + use<>> {
        let token = self.access_token.as_deref().ok_or_else(|| {
            HarnessError::Protocol("Backend access token is not initialized".into())
        })?;
        let request = self
            .client
            .post(self.worker_url(worker_id, "restore")?)
            .bearer_auth(token)
            .timeout(STARTUP_WAIT)
            .json(&serde_json::json!({"request_id": request_id,
                "expected_observation_token": expected_observation_token}))
            .build()
            .map_err(|_| HarnessError::Protocol("build pending restore request".into()))?;
        let client = self.client.clone();
        Ok(move || {
            let response = client
                .execute(request)
                .map_err(|_| HarnessError::Protocol("pending restore transport failed".into()))?;
            decode_api_response(response, "pending restore")
        })
    }

    /// Forward one unchanged public restore request through an owned loopback
    /// relay, consume its complete upstream response, and close without delivering
    /// any response bytes. The returned JSON is relay evidence, not caller success.
    pub fn restore_worker_losing_response(
        &self,
        worker_id: &str,
        request_id: &str,
        expected_observation_token: &str,
    ) -> Result<Value> {
        let token = self.access_token.as_deref().ok_or_else(|| {
            HarnessError::Protocol("Backend access token is not initialized".into())
        })?;
        let request = self
            .client
            .post(self.worker_url(worker_id, "restore")?)
            .bearer_auth(token)
            .header(reqwest::header::CONNECTION, "close")
            .timeout(STARTUP_WAIT + EXIT_WAIT)
            .json(&serde_json::json!({
                "request_id": request_id,
                "expected_observation_token": expected_observation_token,
            }))
            .build()
            .map_err(|_| HarnessError::Protocol("build response-loss request".into()))?;
        let evidence = response_loss::drop_response(&self.client, request)?;
        self.append_operation(
            "restore response consumed by relay, caller transport failed",
            0,
        )?;
        Ok(evidence)
    }

    /// Explicit acquisition caller only; never used by ordinary restore tests.
    #[cfg(feature = "fixture-support")]
    pub fn create_acquisition_worker(&self, profile: &str, input: &str) -> Result<Value> {
        if self.acquisition_codex_home.is_none() {
            return Err(HarnessError::Protocol(
                "model acquisition was not enabled".into(),
            ));
        }
        let (server, workspace) = self.backend_target()?;
        self.request_json(
            self.client
                .post(format!(
                    "{server}/api/w/{workspace}/runtimes/{}/workers",
                    self.runtime_id
                ))
                .timeout(Duration::from_secs(60))
                .json(&serde_json::json!({
                    "control_operation_id": format!("fixture-acquisition-{}", now_ms()),
                    "intent": {"kind": "workspace_coding"},
                    "requested_worker_name": "Restore fixture acquisition",
                    "acceptance": {"kind": "run_accepted", "expected_segments": 1},
                    "initial_submit": [{"kind": "text", "content": input}],
                    "profile": {"kind": "named", "value": profile}
                })),
            "create acquisition Worker",
        )
    }

    #[cfg(feature = "fixture-support")]
    pub fn send_acquisition_input(&self, worker_id: &str, content: &str) -> Result<Value> {
        if self.acquisition_codex_home.is_none() {
            return Err(HarnessError::Protocol(
                "model acquisition was not enabled".into(),
            ));
        }
        self.request_json(
            self.client
                .post(self.worker_url(worker_id, "input")?)
                .json(&serde_json::json!({"kind": "user", "content": content})),
            "submit acquisition input",
        )
    }

    pub fn stop_worker(&self, worker_id: &str) -> Result<Value> {
        self.request_json(
            self.client
                .post(self.worker_url(worker_id, "stop")?)
                .json(&serde_json::json!({})),
            "stop Worker",
        )
    }

    /// Authorization stays in memory; callers must not persist or debug this request.
    pub fn worker_protocol_request(&self, worker_id: &str) -> Result<reqwest::blocking::Request> {
        let token = self.access_token.as_deref().ok_or_else(|| {
            HarnessError::Protocol("Backend access token is not initialized".into())
        })?;
        self.client
            .get(self.worker_url(worker_id, "protocol/ws")?)
            .bearer_auth(token)
            .build()
            .map_err(|_| HarnessError::Protocol("build Worker protocol request".into()))
    }

    /// The other environment must reject this environment's fresh bearer even
    /// when both contain identical Workspace/Runtime/Worker IDs. Never logs tokens.
    pub fn assert_authentication_isolated_from(&self, other: &Self) -> Result<()> {
        let token = self
            .access_token
            .as_deref()
            .ok_or_else(|| HarnessError::Protocol("missing source bearer".into()))?;
        if other.access_token.as_deref() == Some(token) {
            return Err(HarnessError::Protocol(
                "environments share authentication material".into(),
            ));
        }
        let (server, workspace) = other.backend_target()?;
        let response = self
            .client
            .get(format!("{server}/api/w/{workspace}/workers"))
            .bearer_auth(token)
            .send()
            .map_err(|_| {
                HarnessError::Protocol("cross-environment authorization request failed".into())
            })?;
        let status = response.status().as_u16();
        other.append_operation("reject other environment bearer", status)?;
        if status != 401 {
            return Err(HarnessError::Protocol(format!(
                "cross-environment bearer was not rejected with 401: {status}"
            )));
        }
        Ok(())
    }

    pub fn install_backend_token(&self, config_home: &Path) -> Result<PathBuf> {
        let server_url = self.required_server_url()?;
        let access_token = self.access_token.as_deref().ok_or_else(|| {
            HarnessError::Protocol("Backend access token is not initialized".to_string())
        })?;
        let token_path = config_home.join("yoi/backend-tokens.json");
        if let Some(parent) = token_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(
            &token_path,
            serde_json::to_vec_pretty(&serde_json::json!({
                "tokens": {
                    server_url: {
                        "token_type": "Bearer",
                        "access_token": access_token,
                    }
                }
            }))?,
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(token_path)
    }

    pub fn create_planning_ticket(&self, title: &str) -> Result<String> {
        let server_url = self.required_server_url()?;
        let workspace_id = self.required_workspace_id()?;
        let created = self.request_json(
            self.client
                .post(format!("{server_url}/api/w/{workspace_id}/tickets"))
                .json(&serde_json::json!({
                    "title": title,
                    "slug": null,
                    "kind": "task",
                    "priority": "P2",
                    "labels": [],
                    "body": "Backend-owned panel E2E fixture.",
                    "author": null,
                    "assignee": null,
                    "readiness": null,
                    "risk_flags": [],
                    "workflow_state": "open",
                    "queued_by": null,
                    "queued_at": null,
                    "repository_key": null,
                    "ref_selector": null,
                })),
            "create Ticket",
        )?;
        json_string(&created, "/id")
    }

    pub fn capture_panel_seed(&self) -> Result<()> {
        let server_url = self.required_server_url()?;
        let workspace_id = self.required_workspace_id()?;
        let tickets = self.request_json(
            self.client.get(format!(
                "{server_url}/api/w/{workspace_id}/tickets/search?state=active"
            )),
            "list panel fixture Tickets",
        )?;
        fs::write(
            self.artifacts_dir.join("panel-seed.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "tickets": tickets,
            }))?,
        )?;
        Ok(())
    }

    pub fn backend_target(&self) -> Result<(&str, &str)> {
        Ok((self.required_server_url()?, self.required_workspace_id()?))
    }

    pub fn server_port(&self) -> Result<u16> {
        url_port(self.required_server_url()?)
    }

    pub fn runtime_port(&self) -> Result<u16> {
        url_port(
            self.runtime_url
                .as_deref()
                .ok_or_else(|| HarnessError::Protocol("Runtime is not started".to_string()))?,
        )
    }

    pub fn server_pid(&self) -> Option<u32> {
        self.server.as_ref().map(ManagedProcess::id)
    }

    pub fn runtime_pid(&self) -> Option<u32> {
        self.runtime.as_ref().map(ManagedProcess::id)
    }

    pub fn shutdown(&mut self) -> Result<()> {
        // 一方の異常でも他方を回収し、再呼出しやroot削除で失敗を消さない。
        shutdown_process(&mut self.runtime, &mut self.runtime_shutdown);
        shutdown_process(&mut self.server, &mut self.server_shutdown);
        let mut errors = Vec::new();
        for (name, outcome) in [
            ("Runtime", &self.runtime_shutdown),
            ("Server", &self.server_shutdown),
        ] {
            if let WorkerProcessShutdownOutcome::Failed { error } = outcome {
                errors.push(format!("{name}: {error}"));
            }
        }
        if self.write_metadata("stopped").is_err() {
            errors.push("write stopped metadata failed".to_string());
        }
        if self.shutdown_error.is_none() && !errors.is_empty() {
            self.shutdown_error = Some(errors.join("; "));
        }
        match &self.shutdown_error {
            Some(error) => Err(HarnessError::Protocol(error.clone())),
            None => Ok(()),
        }
    }

    pub fn cleanup(mut self) -> Result<WorkerEnvironmentCleanupReport> {
        self.cleanup_inner(true)
    }

    fn cleanup_inner(&mut self, strict: bool) -> Result<WorkerEnvironmentCleanupReport> {
        let _ = self.shutdown();
        let mut root_cleanup_error = None;
        if let Some(temp_root) = self.temp_root.take()
            && temp_root.close().is_err()
        {
            root_cleanup_error = Some("remove fixture root failed".to_string());
        }
        let fixture_root_exists_after = self.root.exists();
        if fixture_root_exists_after && root_cleanup_error.is_none() {
            root_cleanup_error = Some("fixture root still exists".to_string());
        }
        let root_cleanup_success = root_cleanup_error.is_none() && !fixture_root_exists_after;
        let cleanup_error = match (&self.shutdown_error, &root_cleanup_error) {
            (Some(shutdown), Some(root)) => Some(format!("{shutdown}; {root}")),
            (Some(error), _) | (_, Some(error)) => Some(error.clone()),
            (None, None) => None,
        };
        let cleanup_success = self.shutdown_error.is_none() && root_cleanup_success;
        let report = WorkerEnvironmentCleanupReport {
            fixture_root: self.root.clone(),
            artifacts_dir: self.artifacts_dir.clone(),
            cleanup_attempted: true,
            cleanup_success,
            fixture_root_exists_after,
            cleanup_error,
            runtime_shutdown: self.runtime_shutdown.clone(),
            server_shutdown: self.server_shutdown.clone(),
            root_cleanup_success,
            root_cleanup_error,
            report_path: self.artifacts_dir.join("cleanup.json"),
        };
        fs::write(&report.report_path, serde_json::to_vec_pretty(&report)?)?;
        if strict && !report.cleanup_success {
            return Err(HarnessError::Protocol(format!(
                "Worker E2E cleanup failed; see {}",
                report.report_path.display()
            )));
        }
        Ok(report)
    }

    fn wait_for_server_health(&self, server_url: &str) -> Result<()> {
        let deadline = Instant::now() + STARTUP_WAIT;
        loop {
            let last = match self.client.get(format!("{server_url}/health")).send() {
                Ok(response) if response.status().is_success() => return Ok(()),
                Ok(response) => format!("HTTP {}", response.status()),
                Err(error) => error.to_string(),
            };
            if Instant::now() >= deadline {
                return Err(HarnessError::Protocol(format!(
                    "Server health did not become ready: {last}"
                )));
            }
            if let Some(server) = self.server.as_ref()
                && !server.is_running()
            {
                return Err(HarnessError::Protocol(
                    "Server exited before health became ready".to_string(),
                ));
            }
            thread::sleep(HTTP_WAIT_STEP);
        }
    }

    fn request_json(&self, request: RequestBuilder, operation: &str) -> Result<Value> {
        let request = if let Some(token) = self.access_token.as_deref() {
            request.bearer_auth(token)
        } else {
            request
        };
        let response = request
            .send()
            .map_err(|error| HarnessError::Protocol(format!("{operation}: {error}")))?;
        self.append_operation(operation, response.status().as_u16())?;
        decode_api_response(response, operation)
    }

    fn append_operation(&self, operation: &str, status: u16) -> Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.artifacts_dir.join("operations.jsonl"))?;
        serde_json::to_writer(
            &mut file,
            &serde_json::json!({
                "ts_ms": now_ms(),
                "operation": operation,
                "status": status,
            }),
        )?;
        writeln!(file)?;
        Ok(())
    }

    fn run_command(
        &self,
        binary: &Path,
        args: &[&str],
        redact_stdout: bool,
    ) -> Result<std::process::Output> {
        self.run_command_with_timeout(binary, args, redact_stdout, SETUP_WAIT)
    }

    fn run_command_with_timeout(
        &self,
        binary: &Path,
        args: &[&str],
        redact_stdout: bool,
        timeout: Duration,
    ) -> Result<std::process::Output> {
        let output = self.capture_command(binary, args, redact_stdout, timeout)?;
        if !output.status.success() {
            return Err(HarnessError::CommandFailed {
                program: binary.to_path_buf(),
                args: args.iter().map(|arg| (*arg).to_string()).collect(),
                status: output.status,
                stdout: if redact_stdout {
                    "<redacted>".to_string()
                } else {
                    bounded_text(&output.stdout, MAX_COMMAND_OUTPUT_BYTES)
                },
                stderr: bounded_text(&output.stderr, MAX_COMMAND_OUTPUT_BYTES),
            });
        }
        Ok(output)
    }

    /// Run a product CLI with isolated HOME/XDG/cwd and the shared bounded capture.
    /// Nonzero exits are returned for assertions; timeout/output overflow are errors.
    /// Arguments/output enter artifacts: do not pass bearer secrets or mint tokens here.
    pub fn run_cli(&self, binary: &Path, args: &[&str]) -> Result<std::process::Output> {
        self.capture_command(binary, args, false, SETUP_WAIT)
    }

    /// 短い非秘密の対話回答だけを渡す。process管理と出力制限は通常CLIと共有する。
    pub fn run_cli_with_input(
        &self,
        binary: &Path,
        args: &[&str],
        input: &[u8],
    ) -> Result<std::process::Output> {
        if input.len() > 4096 {
            return Err(HarnessError::Protocol(
                "CLI input exceeds fixture bound".into(),
            ));
        }
        self.capture_command_with_input(binary, args, false, SETUP_WAIT, Some(input))
    }

    fn capture_command(
        &self,
        binary: &Path,
        args: &[&str],
        redact_stdout: bool,
        timeout: Duration,
    ) -> Result<std::process::Output> {
        self.capture_command_with_input(binary, args, redact_stdout, timeout, None)
    }

    fn capture_command_with_input(
        &self,
        binary: &Path,
        args: &[&str],
        redact_stdout: bool,
        timeout: Duration,
        input: Option<&[u8]>,
    ) -> Result<std::process::Output> {
        let mut command = self.isolated_command(binary);
        command.args(args).stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        // credentialを含むstdoutは呼出元へだけ返す。raw fileは作らない。
        let mut process = ManagedProcess::spawn_captured(
            "setup command",
            command,
            None,
            None,
            CaptureLimits::command_output(),
        )?;
        if let Some(input) = input {
            let mut stdin = process
                .child
                .stdin
                .take()
                .ok_or_else(|| HarnessError::Protocol("CLI stdin is unavailable".into()))?;
            stdin.write_all(input)?;
        }
        let result = process.collect_output(timeout);
        let output = result.as_ref().ok();
        let mut log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.artifacts_dir.join("setup-commands.jsonl"))?;
        serde_json::to_writer(
            &mut log,
            &serde_json::json!({
                "ts_ms": now_ms(),
                "binary": binary,
                "args": args,
                "status": output.and_then(|output| output.status.code()),
                "stdout": if redact_stdout {
                    "<redacted>".to_string()
                } else {
                    output.map(|output| bounded_text(&output.stdout, MAX_COMMAND_OUTPUT_BYTES))
                        .unwrap_or_default()
                },
                "stderr": output.map(|output| bounded_text(&output.stderr, MAX_COMMAND_OUTPUT_BYTES))
                    .unwrap_or_default(),
                "error": result.as_ref().err().map(ToString::to_string),
                "env_clear": true,
            }),
        )?;
        writeln!(log)?;
        result
    }

    /// browser toolだけに必要なtool探索設定を引き継ぎ、profile・HOME・XDG・一時領域は
    /// このfixtureへ閉じ込める。DENO_DIR/PLAYWRIGHT_BROWSERS_PATHはインストール済みtoolの
    /// 供給元であり、製品データや認証情報を引き継ぐ経路にはしない。
    pub fn browser_command(&self, binary: &Path) -> Result<Command> {
        let snapshot: std::collections::HashMap<_, _> = std::env::vars_os().collect();
        let mut command = self.isolated_command(binary);
        for name in ["PATH", "DENO_DIR", "PLAYWRIGHT_BROWSERS_PATH"] {
            if let Some(value) = snapshot.get(std::ffi::OsStr::new(name)) {
                command.env(name, value);
            }
        }
        let temporary = self.root.join("browser-tmp");
        let cache = self.root.join("browser-cache");
        fs::create_dir_all(&temporary)?;
        fs::create_dir_all(&cache)?;
        command
            .env("TMPDIR", temporary)
            .env("XDG_CACHE_HOME", cache);
        Ok(command)
    }

    /// fixture所有の設定だけを切り替え、呼出元やuser managerの設定は変更しない。
    /// 小さい固定上限は明示選択するcommand隔離シナリオ専用とする。
    pub fn use_systemd_command_host(
        &mut self,
        executable_path: std::ffi::OsString,
        user_bus_address: std::ffi::OsString,
    ) -> Result<()> {
        if self.runtime.is_some() || self.server.is_some() {
            return Err(HarnessError::Protocol(
                "command host must be selected before startup".into(),
            ));
        }
        self.write_command_host_config(
            "isolation = \"systemd\"\nmemory_max = 33554432\nparallel = 2\n",
        )?;
        self.command_host_environment = Some((executable_path, user_bus_address));
        Ok(())
    }

    /// owner認証を保ったdecision応答喪失。relayはupstreamの完全応答後に切断する。
    pub fn lose_backend_response(&self, path: &str, body: &Value) -> Result<Value> {
        if !path.starts_with("/api/") {
            return Err(HarnessError::Protocol("expected a Backend API path".into()));
        }
        let request = self
            .client
            .post(format!("{}{path}", self.required_server_url()?))
            .bearer_auth(
                self.access_token
                    .as_ref()
                    .ok_or_else(|| HarnessError::Protocol("missing fixture owner token".into()))?,
            )
            .json(body)
            .build()
            .map_err(|_| HarnessError::Protocol("build owner decision request".into()))?;
        response_loss::drop_response(&self.client, request)
    }

    /// Exercise an authenticated product API; rejected bodies are never retained.
    pub fn request_backend_json(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        if !path.starts_with("/api/") {
            return Err(HarnessError::Protocol(
                "expected an absolute Backend API path".into(),
            ));
        }
        let method = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|_| HarnessError::Protocol("invalid method".into()))?;
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.required_server_url()?))
            .timeout(Duration::from_secs(20));
        if let Some(body) = body {
            request = request.json(body);
        }
        self.request_json(request, "command isolation product request")
    }

    /// A foreground product CLI shares the existing bounded capture and RAII owner.
    pub fn start_product_cli(&self, name: &str, args: &[&str]) -> Result<ProductCliProcess> {
        if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') || name.is_empty() {
            return Err(HarnessError::Protocol("invalid CLI artifact name".into()));
        }
        let binary = self.binaries.binary("yoi")?;
        let mut command = self.runtime_command(&binary);
        command.args(args).stdin(Stdio::null());
        Ok(ProductCliProcess(ManagedProcess::spawn(
            name,
            command,
            &self.artifacts_dir.join(format!("{name}.stdout.log")),
            &self.artifacts_dir.join(format!("{name}.stderr.log")),
        )?))
    }

    fn runtime_command(&self, binary: &Path) -> Command {
        #[allow(unused_mut)]
        let mut command = self.isolated_command(binary);
        if let Some((path, bus)) = &self.command_host_environment {
            command
                .env("PATH", path)
                .env("DBUS_SESSION_BUS_ADDRESS", bus);
        }
        #[cfg(feature = "fixture-support")]
        if let Some(home) = &self.acquisition_codex_home {
            command.env("CODEX_HOME", home);
        }
        command
    }

    fn write_command_host_config(&self, configuration: &str) -> Result<()> {
        let config_dir = self.xdg_config_home.join("yoi");
        fs::create_dir_all(&config_dir)?;
        fs::write(config_dir.join("command-host.toml"), configuration)?;
        Ok(())
    }

    fn isolated_command(&self, binary: &Path) -> Command {
        let mut command = Command::new(binary);
        command
            .current_dir(&self.root)
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_DATA_HOME", &self.xdg_data_home)
            .env("XDG_STATE_HOME", &self.xdg_state_home)
            .env("XDG_CONFIG_HOME", &self.xdg_config_home)
            .env("XDG_RUNTIME_DIR", &self.xdg_runtime_dir);
        command
    }

    fn required_server_url(&self) -> Result<&str> {
        self.server_url
            .as_deref()
            .ok_or_else(|| HarnessError::Protocol("Server is not started".to_string()))
    }

    fn required_workspace_id(&self) -> Result<&str> {
        self.workspace_id
            .as_deref()
            .ok_or_else(|| HarnessError::Protocol("Workspace is not created".to_string()))
    }

    fn write_metadata(&self, phase: &str) -> Result<()> {
        fs::write(
            self.artifacts_dir.join("worker-environment.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "phase": phase,
                "fixture_root": self.root,
                "server_data_dir": self.server_data_dir,
                "runtime_data_dir": self.runtime_data_dir,
                "home": self.home,
                "xdg_data_home": self.xdg_data_home,
                "xdg_state_home": self.xdg_state_home,
                "xdg_config_home": self.xdg_config_home,
                "xdg_runtime_dir": self.xdg_runtime_dir,
                "server_config": self.server_config,
                "artifacts_dir": self.artifacts_dir,
                "workspace_id": self.workspace_id,
                "runtime_id": self.runtime_id,
                "account_handle": self.account_handle,
                "server_url": self.server_url,
                "runtime_url": self.runtime_url,
                "server_pid": self.server_pid(),
                "runtime_pid": self.runtime_pid(),
                "env_clear": true,
                "runtime_log_budget": {
                    "memory_bytes_per_stream": MAX_PROCESS_LOG_BYTES,
                    "file_mode": if self.runtime_diagnostics.is_some() { "stream_until_trial_deadline" } else { "bounded_prefix" },
                    "file_payload_limit": self.runtime_diagnostics.is_none().then_some(MAX_PROCESS_LOG_BYTES),
                },
                "server_log_budget": {
                    "memory_bytes_per_stream": MAX_PROCESS_LOG_BYTES,
                    "file_mode": if self.server_diagnostic_file_deadline.is_some() { "stream_until_trial_deadline" } else { "bounded_prefix" },
                    "file_payload_limit": self.server_diagnostic_file_deadline.is_none().then_some(MAX_PROCESS_LOG_BYTES),
                    "file_deadline_remaining_ms": self.server_diagnostic_file_deadline.map(|d| d.saturating_duration_since(Instant::now()).as_millis()),
                    "ordinary_file_marker_bytes": LOG_TRUNCATION_MARKER.len(),
                },
                "command_isolation": self.command_host_environment.as_ref().map(|_| serde_json::json!({
                    "mode": "systemd", "memory_max": 33554432_u64, "parallel": 2,
                    "user_bus_explicit": true,
                })),
                "credentials_persisted_to_artifacts": false,
            }))?,
        )?;
        Ok(())
    }
}

// The operation is a caller-owned static label, never a response field. Refused
// response bodies may contain secrets; do not even collect them for diagnostics.
fn decode_api_response(response: reqwest::blocking::Response, operation: &str) -> Result<Value> {
    let status = response.status();
    if !status.is_success() {
        return Err(HarnessError::Protocol(format!(
            "{operation} returned HTTP {}",
            status.as_u16()
        )));
    }
    let mut body = std::io::Read::take(response, MAX_COMMAND_OUTPUT_BYTES as u64 + 1);
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut body, &mut bytes)
        .map_err(|_| HarnessError::Protocol(format!("{operation}: response read failed")))?;
    if bytes.len() > MAX_COMMAND_OUTPUT_BYTES {
        return Err(HarnessError::Protocol(format!(
            "{operation}: response byte budget exceeded"
        )));
    }
    serde_json::from_slice(&bytes).map_err(HarnessError::from)
}

impl Drop for WorkerE2eEnvironment {
    fn drop(&mut self) {
        if self.temp_root.is_some() {
            let _ = self.cleanup_inner(false);
        } else if self.runtime.is_some() || self.server.is_some() {
            let _ = self.shutdown();
        }
    }
}

fn shutdown_process(
    process: &mut Option<ManagedProcess>,
    outcome: &mut WorkerProcessShutdownOutcome,
) {
    if let Some(mut process) = process.take() {
        let next = match process.shutdown(EXIT_WAIT) {
            Ok(_) => WorkerProcessShutdownOutcome::Succeeded,
            // shutdownはstatus／OSエラーだけを返し、captureしたstdout/stderrは含めない。
            Err(error) => WorkerProcessShutdownOutcome::Failed {
                error: error.to_string(),
            },
        };
        if !matches!(outcome, WorkerProcessShutdownOutcome::Failed { .. }) {
            *outcome = next;
        }
    }
}

/// 同じtest binaryの明示選択helperを既存のprocess監督下で実行するfixture。
/// 製品binaryのbuildやBackend/Runtimeの起動を要求しない。
pub struct ProcessFixture {
    allocation: FixtureAllocation,
}

impl ProcessFixture {
    pub fn new(kind: &str) -> Result<Self> {
        Ok(Self {
            allocation: allocate_fixture(kind)?,
        })
    }

    pub fn root(&self) -> &Path {
        &self.allocation.root
    }

    pub fn artifacts_dir(&self) -> &Path {
        &self.allocation.artifacts_dir
    }

    pub fn cleanup(self) -> Result<()> {
        let root = self.allocation.root.clone();
        let artifacts = self.allocation.artifacts_dir.clone();
        let result = self.allocation.temp_root.close();
        fs::write(
            artifacts.join("cleanup.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "fixture_root":root, "cleanup_success":result.is_ok() && !root.exists(),
                "fixture_root_exists_after":root.exists(),
            }))?,
        )?;
        result?;
        if root.exists() {
            return Err(HarnessError::Protocol(
                "process fixture root survived cleanup".into(),
            ));
        }
        Ok(())
    }

    fn private_command(&self, binary: &Path, data_home: &Path) -> Command {
        let mut command = Command::new(binary);
        command
            .env_clear()
            .current_dir(self.root())
            .env("HOME", &self.allocation.home)
            .env("XDG_DATA_HOME", data_home)
            .env("XDG_STATE_HOME", &self.allocation.xdg_state_home)
            .env("XDG_CONFIG_HOME", &self.allocation.xdg_config_home)
            .env("XDG_RUNTIME_DIR", &self.allocation.xdg_runtime_dir)
            .stdin(Stdio::null());
        command
    }

    /// Spawn an explicitly supplied product binary with fixture-only environment
    /// and bounded in-memory capture. Never persist an initial API credential.
    pub fn spawn_private_product(
        &self,
        binary: &Path,
        args: &[&str],
        data_home: &Path,
    ) -> Result<ProductCliProcess> {
        let mut command = self.private_command(binary, data_home);
        command.args(args);
        ManagedProcess::spawn_captured(
            "private product",
            command,
            None,
            None,
            CaptureLimits::command_output(),
        )
        .map(ProductCliProcess)
    }

    /// Run one catalog scenario in a private process: the linked Runtime and
    /// Worker also need fixture-only HOME/XDG, not just the Server subprocess.
    /// PATH selects the test's PostgreSQL and Git; the Server binary is pinned
    /// explicitly. Do not forward the caller's Yoi overrides or proxy settings.
    pub fn run_private_catalog_case(
        &self,
        test_binary: &Path,
        test: &str,
        server_binary: &Path,
        timeout: Duration,
    ) -> Result<()> {
        let search_path = std::env::var_os("PATH").ok_or_else(|| {
            HarnessError::Protocol("catalog tests require PG and Git on PATH".into())
        })?;
        let search_path = std::env::join_paths(
            std::env::split_paths(&search_path).filter(|path| path.is_absolute()),
        )
        .map_err(|error| HarnessError::Protocol(format!("invalid catalog test PATH: {error}")))?;
        let mut command = self.private_command(test_binary, &self.allocation.xdg_data_home);
        command
            .env("PATH", search_path)
            .env("YOI_E2E_SERVER_BIN", server_binary)
            .args(["--ignored", "--exact", test, "--test-threads=1"]);
        let mut child = ManagedProcess::spawn_captured_in_scope(
            "private catalog test",
            command,
            None,
            None,
            CaptureLimits::command_output(),
            ProcessScope::Group,
        )?;
        let output = child.collect_output(timeout)?;
        if !output.status.success()
            || !String::from_utf8_lossy(&output.stdout)
                .lines()
                .any(|line| line.starts_with("test result: ok. 1 passed;"))
        {
            fs::write(self.artifacts_dir().join("case.stdout"), output.stdout)?;
            fs::write(self.artifacts_dir().join("case.stderr"), output.stderr)?;
            return Err(HarnessError::Protocol(format!(
                "expected one successful private catalog case ({test}); status: {}; see {}",
                output.status,
                self.artifacts_dir().display(),
            )));
        }
        Ok(())
    }

    /// fixtureはargvで渡す。環境は共有harnessが隔離したHOME/XDGだけを供給する。
    /// 戻る前にexitと出力readerの回収を確認し、timeoutでも所有childを回収する。
    pub fn run_test_helper(
        &self,
        binary: &Path,
        test: &str,
        fixture: &Path,
        label: &str,
        timeout: Duration,
    ) -> Result<u32> {
        let args = vec![
            "--ignored".to_owned(),
            "--exact".to_owned(),
            test.to_owned(),
            "--nocapture".to_owned(),
            format!("fixture={}", fixture.display()),
        ];
        let mut command = Command::new(binary);
        command
            .args(&args)
            .env_clear()
            .current_dir(self.root())
            .env("HOME", &self.allocation.home)
            .env("XDG_DATA_HOME", &self.allocation.xdg_data_home)
            .env("XDG_STATE_HOME", &self.allocation.xdg_state_home)
            .env("XDG_CONFIG_HOME", &self.allocation.xdg_config_home)
            .env("XDG_RUNTIME_DIR", &self.allocation.xdg_runtime_dir)
            .stdin(Stdio::null());
        let mut process = ManagedProcess::spawn(
            label,
            command,
            &self.artifacts_dir().join(format!("{label}.stdout")),
            &self.artifacts_dir().join(format!("{label}.stderr")),
        )?;
        let pid = process.id();
        let output = process.collect_output(timeout)?;
        fs::write(
            self.artifacts_dir().join(format!("{label}.process.json")),
            serde_json::to_vec_pretty(&serde_json::json!({
                "binary": binary, "args": args, "pid": pid,
                "success": output.status.success(), "exit_code": output.status.code(),
                "env_clear": true, "timeout_ms": timeout.as_millis(),
            }))?,
        )?;
        if !output.status.success() {
            return Err(HarnessError::CommandFailed {
                program: binary.to_owned(),
                args,
                status: output.status,
                stdout: bounded_text(&output.stdout, MAX_COMMAND_OUTPUT_BYTES),
                stderr: bounded_text(&output.stderr, MAX_COMMAND_OUTPUT_BYTES),
            });
        }
        Ok(pid)
    }
}

/// An owned foreground CLI, with the same drop/timeout cleanup as other products.
#[derive(Debug)]
pub struct ProductCliProcess(ManagedProcess);

impl ProductCliProcess {
    pub fn wait_for_address(&self, marker: &str, timeout: Duration) -> Result<String> {
        self.0.wait_for_address(marker, timeout)
    }

    /// Returns private stdout/stderr to the caller. Do not include it in a
    /// diagnostic if the binary can emit credentials.
    pub fn collect_private_output(mut self, timeout: Duration) -> Result<std::process::Output> {
        self.0.collect_output(timeout)
    }
    pub fn assert_running(&mut self) -> Result<()> {
        if self.0.child.try_wait()?.is_some() {
            return Err(HarnessError::Protocol(
                "product CLI exited unexpectedly; see bounded CLI logs".into(),
            ));
        }
        Ok(())
    }

    pub fn shutdown(mut self) -> Result<()> {
        self.0.shutdown(EXIT_WAIT).map(|_| ())
    }

    /// Inject an abrupt exit only into this owned child, then reap it.
    #[cfg(unix)]
    pub fn kill_for_test(mut self) -> Result<()> {
        use std::os::unix::process::ExitStatusExt;

        let status = self.0.kill_and_reap(EXIT_WAIT)?;
        self.0.join_readers_until(Instant::now() + EXIT_WAIT)?;
        if status.signal() != Some(libc::SIGKILL) {
            return Err(HarnessError::Protocol(format!(
                "expected injected SIGKILL, got {status}"
            )));
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum FileCapture {
    Bounded(usize),
    DiagnosticUntil(Instant),
}

#[derive(Clone, Copy)]
struct CaptureLimits {
    memory: usize,
    file: FileCapture,
}

impl CaptureLimits {
    const fn uniform(bytes: usize) -> Self {
        Self {
            memory: bytes,
            file: FileCapture::Bounded(bytes),
        }
    }

    const fn command_output() -> Self {
        Self {
            memory: MAX_COMMAND_OUTPUT_BYTES + 1,
            file: FileCapture::Bounded(MAX_PROCESS_LOG_BYTES),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum ProcessScope {
    Child,
    Group,
}

#[derive(Debug)]
struct ManagedProcess {
    scope: ProcessScope,
    diagnostic_files: bool,
    name: String,
    child: Child,
    stdout: Arc<Mutex<Vec<u8>>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    readers: Vec<JoinHandle<std::io::Result<()>>>,
}

impl ManagedProcess {
    fn spawn(name: &str, command: Command, stdout_path: &Path, stderr_path: &Path) -> Result<Self> {
        Self::spawn_captured(
            name,
            command,
            Some(stdout_path.to_path_buf()),
            Some(stderr_path.to_path_buf()),
            CaptureLimits::uniform(MAX_PROCESS_LOG_BYTES),
        )
    }

    fn spawn_captured(
        name: &str,
        command: Command,
        stdout_path: Option<PathBuf>,
        stderr_path: Option<PathBuf>,
        limits: CaptureLimits,
    ) -> Result<Self> {
        Self::spawn_captured_in_scope(
            name,
            command,
            stdout_path,
            stderr_path,
            limits,
            ProcessScope::Child,
        )
    }

    fn spawn_captured_in_scope(
        name: &str,
        mut command: Command,
        stdout_path: Option<PathBuf>,
        stderr_path: Option<PathBuf>,
        limits: CaptureLimits,
        scope: ProcessScope,
    ) -> Result<Self> {
        if matches!(scope, ProcessScope::Group) {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn()?;
        let stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| HarnessError::Protocol(format!("{name} stdout was not piped")))?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| HarnessError::Protocol(format!("{name} stderr was not piped")))?;
        let stop_owned = if matches!(limits.file, FileCapture::DiagnosticUntil(_)) {
            // A pidfd cannot target an unrelated process after PID reuse.
            use std::os::fd::FromRawFd;
            #[cfg(target_os = "linux")]
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id(), 0) };
            #[cfg(not(target_os = "linux"))]
            let fd: libc::c_long = -1;
            if fd < 0 {
                let _ = child.kill();
                let _ = child.wait();
                return Err(HarnessError::Protocol(
                    "diagnostic capture cannot bind owned process".into(),
                ));
            }
            Some(Arc::new(unsafe {
                std::os::fd::OwnedFd::from_raw_fd(fd as i32)
            }))
        } else {
            None
        };
        let stdout = Arc::new(Mutex::new(Vec::new()));
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let readers = vec![
            capture_stream(
                stdout_pipe,
                stdout_path,
                Arc::clone(&stdout),
                limits,
                stop_owned.clone(),
            ),
            capture_stream(
                stderr_pipe,
                stderr_path,
                Arc::clone(&stderr),
                limits,
                stop_owned,
            ),
        ];
        Ok(Self {
            scope,
            diagnostic_files: matches!(limits.file, FileCapture::DiagnosticUntil(_)),
            name: name.to_string(),
            child,
            stdout,
            stderr,
            readers,
        })
    }

    fn id(&self) -> u32 {
        self.child.id()
    }

    fn is_running(&self) -> bool {
        unsafe { libc::kill(self.child.id() as i32, 0) == 0 }
    }

    fn wait_for_address(&self, marker: &str, timeout: Duration) -> Result<String> {
        let start = Instant::now();
        loop {
            // stdout/stderrの結合で補った改行をready記録と誤認しない。
            // readerが受信した各streamの完全な行だけを判定する。
            let address = [&self.stdout, &self.stderr]
                .into_iter()
                .find_map(|capture| {
                    let bytes = capture.lock().ok()?;
                    parse_address_after(&String::from_utf8_lossy(&bytes), marker)
                });
            if let Some(address) = address {
                return Ok(address);
            }
            let output = self.output();
            if start.elapsed() >= timeout {
                return Err(HarnessError::Protocol(format!(
                    "timed out waiting for {} address after {marker:?}; bounded output: {}",
                    self.name,
                    bounded_text(output.as_bytes(), 8 * 1024)
                )));
            }
            let rc = unsafe { libc::kill(self.child.id() as i32, 0) };
            if rc != 0 {
                return Err(HarnessError::Protocol(format!(
                    "{} exited before publishing its address; bounded output: {}",
                    self.name,
                    bounded_text(output.as_bytes(), 8 * 1024)
                )));
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn output(&self) -> String {
        let stdout = self
            .stdout
            .lock()
            .map(|value| value.clone())
            .unwrap_or_default();
        let stderr = self
            .stderr
            .lock()
            .map(|value| value.clone())
            .unwrap_or_default();
        format!(
            "{}\n{}",
            String::from_utf8_lossy(&stdout),
            String::from_utf8_lossy(&stderr)
        )
    }

    fn collect_output(&mut self, timeout: Duration) -> Result<std::process::Output> {
        let deadline = Instant::now() + timeout;
        let result = self.wait_until(deadline);
        let status = match result {
            Ok(Some(status)) => status,
            other => {
                // timeoutでも所有childをkillしてreapする。出力は診断へコピーしない。
                let _ = self.kill_and_reap(EXIT_WAIT);
                let _ = self.join_readers_until(Instant::now() + EXIT_WAIT);
                return match other {
                    Err(error) => Err(error),
                    _ => Err(HarnessError::Protocol(
                        "setup command deadline exceeded".into(),
                    )),
                };
            }
        };
        // child終了後もpipeが保持される場合を、同じsetup deadlineで失敗にする。
        self.join_readers_until(deadline)?;
        let stdout = self
            .stdout
            .lock()
            .map_err(|_| HarnessError::Protocol("setup stdout capture poisoned".into()))?
            .clone();
        let stderr = self
            .stderr
            .lock()
            .map_err(|_| HarnessError::Protocol("setup stderr capture poisoned".into()))?
            .clone();
        if stdout.len() > MAX_COMMAND_OUTPUT_BYTES || stderr.len() > MAX_COMMAND_OUTPUT_BYTES {
            return Err(HarnessError::Protocol(
                "setup command output byte budget exceeded".into(),
            ));
        }
        Ok(std::process::Output {
            status,
            stdout,
            stderr,
        })
    }

    fn wait_until(&mut self, deadline: Instant) -> Result<Option<ExitStatus>> {
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(Some(status));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            thread::sleep(remaining.min(Duration::from_millis(20)));
        }
    }

    fn kill_and_reap(&mut self, timeout: Duration) -> Result<ExitStatus> {
        if let Ok(Some(status)) = self.child.try_wait() {
            return Ok(status);
        }
        // The private catalog case owns a Server and PostgreSQL subprocess.
        // While the group leader is still unreaped, its ID cannot name an
        // unrelated group. Do not signal a group after observing leader exit.
        if matches!(self.scope, ProcessScope::Group) {
            let _ = unsafe { libc::kill(-(self.child.id() as i32), libc::SIGKILL) };
        }
        // killと自然終了の競合ではtry_waitで回収を確認する。
        let _ = self.child.kill();
        self.wait_until(Instant::now() + timeout)?.ok_or_else(|| {
            HarnessError::Protocol(format!(
                "{} could not be reaped within {timeout:?}",
                self.name
            ))
        })
    }

    fn shutdown(&mut self, timeout: Duration) -> Result<ExitStatus> {
        let result = (|| {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            let signal_result = unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
            if signal_result != 0 {
                return Err(io_error("send SIGTERM", std::io::Error::last_os_error()));
            }
            self.wait_until(Instant::now() + timeout)?.ok_or_else(|| {
                HarnessError::Protocol(format!("{} did not exit within {timeout:?}", self.name))
            })
        })();
        if result.is_err() {
            let _ = self.kill_and_reap(EXIT_WAIT);
        }
        let readers = self.join_readers_until(Instant::now() + EXIT_WAIT);
        let status = result?;
        readers?;
        self.require_successful_exit(status)
    }

    fn require_successful_exit(&self, status: ExitStatus) -> Result<ExitStatus> {
        if status.success() {
            Ok(status)
        } else {
            Err(HarnessError::Protocol(format!(
                "{} did not complete graceful shutdown: {status}",
                self.name
            )))
        }
    }

    fn join_readers_until(&mut self, deadline: Instant) -> Result<()> {
        let mut failed = false;
        while !self.readers.is_empty() {
            let mut index = 0;
            while index < self.readers.len() {
                if self.readers[index].is_finished() {
                    let reader = self.readers.swap_remove(index);
                    if !matches!(reader.join(), Ok(Ok(()))) {
                        failed = true;
                    }
                } else {
                    index += 1;
                }
            }
            if self.readers.is_empty() {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // stdのblocking Readは取消せない。異常なpipe保持時はthreadをdetachし、
                // 呼出元の待機だけをboundedにする。子孫processの回収までは保証しない。
                self.readers.clear();
                return Err(HarnessError::Protocol(format!(
                    "{} output readers did not finish before deadline",
                    self.name
                )));
            }
            thread::sleep(remaining.min(Duration::from_millis(20)));
        }
        if failed {
            return Err(HarnessError::Protocol(format!(
                "{} {}",
                self.name,
                if self.diagnostic_files {
                    "diagnostic capture incomplete"
                } else {
                    "output reader failed"
                }
            )));
        }
        Ok(())
    }
}

impl Drop for ManagedProcess {
    fn drop(&mut self) {
        let _ = self.kill_and_reap(EXIT_WAIT);
        let _ = self.join_readers_until(Instant::now() + EXIT_WAIT);
    }
}

fn diagnostic_required_space(
    written: u64,
    elapsed: Duration,
    remaining: Duration,
    next: usize,
) -> u128 {
    // Forecast from observed output, not an arbitrary byte cap. Include the next
    // write and conservatively use the observed average through the deadline.
    let observed = u128::from(written).saturating_add(next as u128);
    (next as u128)
        .saturating_add(observed.saturating_mul(remaining.as_nanos()) / elapsed.as_nanos().max(1))
}

fn available_file_space(file: &File) -> std::io::Result<u128> {
    use std::os::fd::AsRawFd;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::fstatvfs(file.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::other(
            "diagnostic capture incomplete: capacity query failed",
        ));
    }
    let stat = unsafe { stat.assume_init() };
    Ok(u128::from(stat.f_bavail) * u128::from(stat.f_frsize))
}

fn capture_stream(
    mut stream: impl Read + Send + 'static,
    path: Option<PathBuf>,
    shared: Arc<Mutex<Vec<u8>>>,
    limits: CaptureLimits,
    stop_owned: Option<Arc<std::os::fd::OwnedFd>>,
) -> JoinHandle<std::io::Result<()>> {
    thread::spawn(move || {
        let result = (|| {
            let mut file = match (path, limits.file) {
                (Some(path), FileCapture::DiagnosticUntil(_)) => Some(
                    OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path)
                        .map_err(|_| {
                            std::io::Error::other("diagnostic capture incomplete: file open failed")
                        })?,
                ),
                (path, FileCapture::Bounded(_)) => path.and_then(|path| File::create(path).ok()),
                (None, FileCapture::DiagnosticUntil(_)) => {
                    return Err(std::io::Error::other(
                        "diagnostic capture incomplete: no file",
                    ));
                }
            };
            let started = Instant::now();
            let mut written = 0u64;
            let mut truncated = false;
            let mut buffer = [0u8; 4096];
            loop {
                let count = match stream.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => count,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        return Err(std::io::Error::other(
                            "process capture incomplete: pipe read failed",
                        ));
                    }
                };
                if let Ok(mut captured) = shared.lock()
                    && captured.len() < limits.memory
                {
                    let keep = count.min(limits.memory - captured.len());
                    captured.extend_from_slice(&buffer[..keep]);
                }
                if let Some(file) = file.as_mut() {
                    match limits.file {
                        FileCapture::Bounded(limit) => {
                            let keep = count.min(limit.saturating_sub(written as usize));
                            if keep > 0 {
                                let _ = file.write_all(&buffer[..keep]);
                                written += keep as u64;
                            }
                            if keep < count && !truncated {
                                let _ = file.write_all(LOG_TRUNCATION_MARKER);
                                truncated = true;
                            }
                        }
                        FileCapture::DiagnosticUntil(deadline) => {
                            let now = Instant::now();
                            if now >= deadline {
                                return Err(std::io::Error::other(
                                    "diagnostic capture incomplete: trial deadline reached",
                                ));
                            }
                            if available_file_space(file)?
                                < diagnostic_required_space(
                                    written,
                                    now.duration_since(started),
                                    deadline - now,
                                    count,
                                )
                            {
                                return Err(std::io::Error::other(
                                    "diagnostic capture incomplete: observed output forecast exceeds free space",
                                ));
                            }
                            file.write_all(&buffer[..count]).map_err(|_| {
                                std::io::Error::other(
                                    "diagnostic capture incomplete: file write failed",
                                )
                            })?;
                            written += count as u64;
                        }
                    }
                }
            }
            Ok(())
        })();
        if result.is_err()
            && let Some(pidfd) = stop_owned
        {
            use std::os::fd::AsRawFd;
            #[cfg(target_os = "linux")]
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    pidfd.as_raw_fd(),
                    libc::SIGTERM,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                );
            }
        }
        result
    })
}

fn parse_address_after(output: &str, marker: &str) -> Option<String> {
    output
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n'))
        .find_map(|line| {
            let rest = line.split_once(marker)?.1;
            let address = rest
                .trim_start()
                .split(|character: char| {
                    character.is_whitespace() || character == ';' || character == '`'
                })
                .next()?
                .trim_start_matches("http://")
                .trim_end_matches('/');
            let socket: std::net::SocketAddr = address.parse().ok()?;
            (socket.port() != 0).then(|| address.to_string())
        })
}

fn assert_absent_or_empty(path: &Path, label: &str) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    if path.is_dir() && fs::read_dir(path)?.next().is_none() {
        return Ok(());
    }
    Err(HarnessError::Protocol(format!(
        "{label} {} must start empty",
        path.display()
    )))
}

fn require_compatible_connection(connection: &Value) -> Result<()> {
    if connection.get("status").and_then(Value::as_str) != Some("compatible") {
        return Err(HarnessError::Protocol(
            "Runtime connection was not compatible".to_owned(),
        ));
    }
    Ok(())
}

fn require_registered_runtime(runtimes: &Value, runtime_id: &str, binding_id: &str) -> Result<()> {
    let connected = runtimes
        .get("items")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().any(|item| {
                item.get("runtime_id").and_then(Value::as_str) == Some(runtime_id)
                    && item
                        .pointer("/management/binding/binding_id")
                        .and_then(Value::as_str)
                        == Some(binding_id)
            })
        });
    if !connected {
        return Err(HarnessError::Protocol(
            "Runtime registration did not match the verified binding".to_owned(),
        ));
    }
    Ok(())
}

fn require_empty_worker_list(workers: &Value) -> Result<()> {
    if workers
        .get("items")
        .and_then(Value::as_array)
        .is_none_or(|items| !items.is_empty())
    {
        return Err(HarnessError::Protocol(
            "fresh Worker list is not empty or has invalid shape".to_owned(),
        ));
    }
    Ok(())
}

fn json_string(value: &Value, pointer: &'static str) -> Result<String> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| HarnessError::Protocol(format!("JSON response omitted string at {pointer}")))
}

fn url_port(url: &str) -> Result<u16> {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.port())
        .ok_or_else(|| HarnessError::Protocol(format!("URL has no explicit port: {url}")))
}

fn bounded_text(bytes: &[u8], limit: usize) -> String {
    let keep = bytes.len().min(limit);
    let mut text = String::from_utf8_lossy(&bytes[..keep]).into_owned();
    if bytes.len() > keep {
        text.push_str("\n<bounded output truncated>");
    }
    text
}

fn io_error(operation: &str, error: std::io::Error) -> HarnessError {
    HarnessError::Protocol(format!("{operation}: {error}"))
}

#[cfg(test)]
mod startup_address_tests {
    use super::*;

    #[test]
    fn command_host_selection_uses_owned_config_without_environment_overrides() -> Result<()> {
        let artifacts = tempfile::tempdir()?;
        let mut environment = synthetic_environment(artifacts.path())?;
        environment.write_command_host_config("isolation = \"unconfined\"\n")?;
        let config = environment.xdg_config_home.join("yoi/command-host.toml");
        let unconfined: toml::Value = toml::from_str(&fs::read_to_string(&config)?).unwrap();
        assert_eq!(unconfined["isolation"].as_str(), Some("unconfined"));

        environment.use_systemd_command_host("/owned/bin".into(), "unix:path=/owned/bus".into())?;
        let systemd: toml::Value = toml::from_str(&fs::read_to_string(&config)?).unwrap();
        assert_eq!(systemd["isolation"].as_str(), Some("systemd"));
        assert_eq!(systemd["memory_max"].as_integer(), Some(33554432));
        assert_eq!(systemd["parallel"].as_integer(), Some(2));
        for command in [
            environment.isolated_command(Path::new("server")),
            environment.runtime_command(Path::new("runtime")),
        ] {
            let config_home = command
                .get_envs()
                .find_map(|(key, value)| (key == "XDG_CONFIG_HOME").then_some(value).flatten())
                .expect("owned child config directory");
            assert_eq!(Path::new(config_home).join("yoi/command-host.toml"), config);
            assert!(
                !command
                    .get_envs()
                    .any(|(key, _)| key.to_string_lossy().starts_with("YOI_WORKDIR_COMMAND_"))
            );
        }
        let runtime = environment.runtime_command(Path::new("runtime"));
        let selected = |name: &str| {
            runtime
                .get_envs()
                .find_map(|(key, value)| (key == name).then_some(value).flatten())
        };
        assert_eq!(selected("PATH"), Some(std::ffi::OsStr::new("/owned/bin")));
        assert_eq!(
            selected("DBUS_SESSION_BUS_ADDRESS"),
            Some(std::ffi::OsStr::new("unix:path=/owned/bus"))
        );
        Ok(())
    }

    #[test]
    fn remote_diagnostics_are_explicit_finite_and_process_only() -> Result<()> {
        let artifacts = tempfile::tempdir()?;
        let mut e = synthetic_environment(artifacts.path())?;
        assert!(e.restart_backend().is_err());
        assert!(matches!(
            e.runtime_capture_limits().file,
            FileCapture::Bounded(MAX_PROCESS_LOG_BYTES)
        ));
        assert!(
            e.stream_runtime_diagnostics_until(&[], Instant::now() + EXIT_WAIT)
                .is_err()
        );
        assert!(
            e.stream_runtime_diagnostics_until(&["target=trace"], Instant::now() + EXIT_WAIT)
                .is_err()
        );
        assert!(
            e.stream_runtime_diagnostics_until(&["safe"], Instant::now())
                .is_err()
        );
        e.stream_runtime_diagnostics_until(
            &["yoi::workspace_request_timing"],
            Instant::now() + EXIT_WAIT,
        )?;
        assert!(matches!(
            e.runtime_capture_limits().file,
            FileCapture::DiagnosticUntil(_)
        ));
        assert_eq!(e.runtime_capture_limits().memory, MAX_PROCESS_LOG_BYTES);
        for command in [
            e.runtime_command(Path::new("/bin/sh")),
            e.server_command(Path::new("/bin/sh")),
        ] {
            assert!(!command.get_envs().any(|(k, _)| k == "RUST_LOG"));
        }
        let output = e
            .runtime_server_command(Path::new("/bin/sh"))
            .args(["-c", "printf '%s' \"$RUST_LOG\""])
            .output()?;
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "warn,yoi::workspace_request_timing=debug"
        );
        e.write_metadata("remote-diagnostics")?;
        let metadata: Value =
            serde_json::from_slice(&fs::read(artifacts.path().join("worker-environment.json"))?)?;
        assert_eq!(
            metadata["runtime_log_budget"]["file_mode"],
            "stream_until_trial_deadline"
        );
        assert!(metadata["runtime_log_budget"]["file_payload_limit"].is_null());
        Ok(())
    }

    #[test]
    fn diagnostic_files_require_explicit_targets_and_finite_trial_deadline() -> Result<()> {
        let artifacts = tempfile::tempdir()?;
        let mut e = synthetic_environment(artifacts.path())?;
        assert!(matches!(
            e.server_capture_limits().file,
            FileCapture::Bounded(MAX_PROCESS_LOG_BYTES)
        ));
        assert!(
            e.stream_server_diagnostic_files_until(Instant::now() + EXIT_WAIT)
                .is_err()
        );
        e.set_server_debug_targets(&["yoi::bound_authorization"])?;
        assert!(
            e.stream_server_diagnostic_files_until(Instant::now())
                .is_err()
        );
        e.stream_server_diagnostic_files_until(Instant::now() + EXIT_WAIT)?;
        assert_eq!(e.server_capture_limits().memory, MAX_PROCESS_LOG_BYTES);
        assert!(matches!(
            e.server_capture_limits().file,
            FileCapture::DiagnosticUntil(_)
        ));
        assert!(e.set_server_debug_targets(&[]).is_err());
        e.write_metadata("diagnostic-configured")?;
        let metadata: Value =
            serde_json::from_slice(&fs::read(artifacts.path().join("worker-environment.json"))?)?;
        assert_eq!(
            metadata["server_log_budget"]["file_mode"],
            "stream_until_trial_deadline"
        );
        assert!(metadata["server_log_budget"]["file_payload_limit"].is_null());
        assert_eq!(
            metadata["server_log_budget"]["memory_bytes_per_stream"],
            MAX_PROCESS_LOG_BYTES
        );
        let mut process = synthetic_process(&e.root, "server", "exit 0")?;
        assert!(
            process
                .wait_until(Instant::now() + EXIT_WAIT)?
                .unwrap()
                .success()
        );
        e.server = Some(process);
        assert!(
            e.stream_server_diagnostic_files_until(Instant::now() + EXIT_WAIT)
                .is_err()
        );
        assert!(e.cleanup()?.cleanup_success);
        Ok(())
    }

    #[test]
    fn bounded_files_keep_exact_prefix_marker_and_drain_to_eof() -> Result<()> {
        use std::sync::atomic::AtomicUsize;
        struct ObservedReader {
            input: std::io::Cursor<Vec<u8>>,
            read: Arc<AtomicUsize>,
        }
        impl Read for ObservedReader {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let count = self.input.read(buffer)?;
                self.read.fetch_add(count, Ordering::Relaxed);
                Ok(count)
            }
        }
        let root = tempfile::tempdir()?;
        for size in [
            MAX_PROCESS_LOG_BYTES - 1,
            MAX_PROCESS_LOG_BYTES,
            MAX_PROCESS_LOG_BYTES + 1,
            MAX_PROCESS_LOG_BYTES * 2,
        ] {
            let path = root.path().join(size.to_string());
            let count = Arc::new(AtomicUsize::new(0));
            let shared = Arc::new(Mutex::new(Vec::new()));
            let reader = ObservedReader {
                input: std::io::Cursor::new(vec![b'x'; size]),
                read: count.clone(),
            };
            capture_stream(
                reader,
                Some(path.clone()),
                shared.clone(),
                CaptureLimits::uniform(MAX_PROCESS_LOG_BYTES),
                None,
            )
            .join()
            .map_err(|_| std::io::Error::other("capture thread panicked"))??;
            assert_eq!(count.load(Ordering::Relaxed), size);
            assert_eq!(
                shared.lock().unwrap().len(),
                size.min(MAX_PROCESS_LOG_BYTES)
            );
            let mut expected = vec![b'x'; size.min(MAX_PROCESS_LOG_BYTES)];
            if size > MAX_PROCESS_LOG_BYTES {
                expected.extend_from_slice(LOG_TRUNCATION_MARKER);
            }
            assert_eq!(fs::read(path)?, expected);
        }
        Ok(())
    }

    #[test]
    fn diagnostic_disk_forecast_uses_observed_rate_and_trial_remaining_time() -> Result<()> {
        assert_eq!(
            diagnostic_required_space(100, Duration::from_secs(2), Duration::from_secs(8), 100),
            900
        );
        assert_eq!(
            diagnostic_required_space(100, Duration::from_secs(2), Duration::ZERO, 100),
            100
        );
        assert_eq!(
            diagnostic_required_space(100, Duration::from_secs(4), Duration::from_secs(8), 100),
            500
        );
        let file = tempfile::tempfile()?;
        assert!(available_file_space(&file)? > 0);
        assert!(
            diagnostic_required_space(u64::MAX, Duration::from_nanos(1), EXIT_WAIT, 4096)
                > available_file_space(&file)?
        );
        Ok(())
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn diagnostic_files_append_past_memory_limit_while_ordinary_files_remain_bounded() -> Result<()>
    {
        for diagnostic in [false, true] {
            let artifacts = tempfile::tempdir()?;
            let mut e = synthetic_environment(artifacts.path())?;
            e.set_server_debug_targets(&["yoi::bound_authorization"])?;
            e.stream_server_diagnostic_files_until(Instant::now() + SETUP_WAIT)?;
            let out = artifacts.path().join("stdout.log");
            let err = artifacts.path().join("stderr.log");
            if diagnostic {
                fs::write(&out, "previous-process\n")?;
            }
            let mut command = e.server_command(Path::new("/bin/sh"));
            command.args(["-c", "printf 'on http://127.0.0.1:12345\\n'; i=0; while [ \"$i\" -lt 257 ]; do printf '%4096s' ''; printf '%4096s' '' >&2; i=$((i+1)); done"]);
            let mut process = if diagnostic {
                ManagedProcess::spawn_captured(
                    "server",
                    command,
                    Some(out.clone()),
                    Some(err.clone()),
                    e.server_capture_limits(),
                )?
            } else {
                ManagedProcess::spawn("ordinary", command, &out, &err)?
            };
            assert_eq!(
                process.wait_for_address("on http://", EXIT_WAIT)?,
                "127.0.0.1:12345"
            );
            assert!(
                process
                    .wait_until(Instant::now() + EXIT_WAIT)?
                    .unwrap()
                    .success()
            );
            process.join_readers_until(Instant::now() + EXIT_WAIT)?;
            assert_eq!(process.stdout.lock().unwrap().len(), MAX_PROCESS_LOG_BYTES);
            assert_eq!(process.stderr.lock().unwrap().len(), MAX_PROCESS_LOG_BYTES);
            let stdout = fs::read(&out)?;
            let stderr = fs::read(&err)?;
            if diagnostic {
                assert!(stdout.starts_with(b"previous-process\non http://127.0.0.1:12345\n"));
                assert_eq!(stderr.len(), 257 * 4096);
                assert!(stdout.len() > MAX_PROCESS_LOG_BYTES);
                assert!(!stdout.ends_with(LOG_TRUNCATION_MARKER));
                assert!(!stderr.ends_with(LOG_TRUNCATION_MARKER));
            } else {
                assert_eq!(
                    stdout.len(),
                    MAX_PROCESS_LOG_BYTES + LOG_TRUNCATION_MARKER.len()
                );
                assert_eq!(
                    stderr.len(),
                    MAX_PROCESS_LOG_BYTES + LOG_TRUNCATION_MARKER.len()
                );
                assert!(
                    stdout.ends_with(LOG_TRUNCATION_MARKER)
                        && stderr.ends_with(LOG_TRUNCATION_MARKER)
                );
            }
            e.server = Some(process);
            assert!(e.cleanup()?.cleanup_success);
        }
        Ok(())
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn diagnostic_capture_deadline_stops_owned_child_and_reports_incomplete() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut command = Command::new("/bin/sh");
        command
            .env_clear()
            .current_dir(root.path())
            .args(["-c", "printf 'diagnostic'; while :; do :; done"]);
        let mut process = ManagedProcess::spawn_captured(
            "diagnostic",
            command,
            Some(root.path().join("stdout.log")),
            Some(root.path().join("stderr.log")),
            CaptureLimits {
                memory: MAX_PROCESS_LOG_BYTES,
                file: FileCapture::DiagnosticUntil(Instant::now()),
            },
        )?;
        let status = process
            .wait_until(Instant::now() + EXIT_WAIT)?
            .expect("capture failure must stop the owned child");
        assert!(!status.success());
        let error = process
            .join_readers_until(Instant::now() + EXIT_WAIT)
            .unwrap_err();
        assert!(error.to_string().contains("diagnostic capture incomplete"));
        assert!(process.readers.is_empty());
        Ok(())
    }

    #[test]
    fn server_debug_targets_are_explicit_child_only_and_reject_filter_syntax() -> Result<()> {
        let artifacts = tempfile::tempdir()?;
        let mut environment = synthetic_environment(artifacts.path())?;
        assert!(
            !environment
                .server_command(Path::new("/bin/sh"))
                .get_envs()
                .any(|(key, _)| key == "RUST_LOG")
        );
        environment.set_server_debug_targets(&["yoi::bound_authorization"])?;
        for invalid in [
            "",
            "warn,other",
            "target=trace",
            "target[field]",
            "target\n",
            "target value",
        ] {
            assert!(environment.set_server_debug_targets(&[invalid]).is_err());
        }
        let mut command = environment.server_command(Path::new("/bin/sh"));
        let keys: Vec<_> = command
            .get_envs()
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            keys,
            vec![
                "HOME",
                "RUST_LOG",
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_RUNTIME_DIR",
                "XDG_STATE_HOME"
            ]
        );
        let child = command.args(["-c", "printf '%s' \"$RUST_LOG\""]).output()?;
        assert!(child.status.success());
        assert_eq!(child.stdout, b"warn,yoi::bound_authorization=debug");
        assert!(
            !environment
                .runtime_command(Path::new("/bin/sh"))
                .get_envs()
                .any(|(key, _)| key == "RUST_LOG")
        );
        Ok(())
    }

    // 製品binary providerを呼ばず、同じ所有・収集・cleanup経路へ合成childだけを接続する。
    fn synthetic_environment(artifacts_dir: &Path) -> Result<WorkerE2eEnvironment> {
        let temp_root = tempfile::tempdir()?;
        let root = temp_root.path().to_path_buf();
        fs::create_dir_all(artifacts_dir)?;
        Ok(WorkerE2eEnvironment {
            temp_root: Some(temp_root),
            home: root.clone(),
            xdg_data_home: root.clone(),
            xdg_state_home: root.clone(),
            xdg_config_home: root.clone(),
            xdg_runtime_dir: root.clone(),
            server_data_dir: root.join("server"),
            runtime_data_dir: root.join("runtime"),
            server_config: root.join("server.toml"),
            artifacts_dir: artifacts_dir.to_path_buf(),
            workspace_id: None,
            runtime_id: "synthetic-runtime".into(),
            account_handle: "synthetic-account".into(),
            server_url: None,
            runtime_url: None,
            server: None,
            runtime: None,
            command_host_environment: None,
            server_debug_targets: Vec::new(),
            server_diagnostic_file_deadline: None,
            runtime_diagnostics: None,
            runtime_shutdown: WorkerProcessShutdownOutcome::NotStarted,
            server_shutdown: WorkerProcessShutdownOutcome::NotStarted,
            shutdown_error: None,
            runtime_public_identity: None,
            access_token: None,
            client: Client::builder().no_proxy().build().unwrap(),
            binaries: WorkerBinaryProviderInfo {
                workspace_root: root.clone(),
                profile: "synthetic".into(),
                binaries: Vec::new(),
            },
            #[cfg(feature = "fixture-support")]
            acquisition_codex_home: None,
            #[cfg(feature = "restore-checkpoints")]
            restore_checkpoint_config: None,
            root,
        })
    }

    fn synthetic_process(root: &Path, name: &str, script: &str) -> Result<ManagedProcess> {
        let mut command = Command::new("/bin/sh");
        command
            .env_clear()
            .current_dir(root)
            .stdin(Stdio::null())
            .args(["-c", script]);
        ManagedProcess::spawn_captured(name, command, None, None, CaptureLimits::command_output())
    }

    fn assert_secret_free(diagnostic: impl std::fmt::Debug) {
        assert!(!format!("{diagnostic:?}").contains("private-test-marker"));
    }

    #[test]
    #[cfg(feature = "fixture-support")]
    fn acquisition_auth_requires_explicit_selection_and_only_reaches_runtime() -> Result<()> {
        let artifacts = tempfile::tempdir()?;
        let credentials = tempfile::tempdir()?;
        let mut environment = synthetic_environment(artifacts.path())?;
        assert!(
            environment
                .create_acquisition_worker("project:fixture-chat", "input")
                .is_err()
        );
        assert!(
            environment
                .send_acquisition_input("worker", "input")
                .is_err()
        );
        assert!(
            environment
                .use_acquisition_codex_home(credentials.path())
                .is_err()
        );
        let has_codex = |command: &Command| {
            command
                .get_envs()
                .any(|(key, value)| key == "CODEX_HOME" && value.is_some())
        };
        assert!(!has_codex(
            &environment.runtime_command(Path::new("runtime"))
        ));
        fs::write(
            credentials.path().join("auth.json"),
            "not a real credential",
        )?;
        environment.use_acquisition_codex_home(credentials.path())?;
        assert!(has_codex(
            &environment.runtime_command(Path::new("runtime"))
        ));
        assert!(!has_codex(
            &environment.isolated_command(Path::new("server"))
        ));
        assert!(!environment.home.join(".codex/auth.json").exists());
        assert_eq!(fs::read_dir(artifacts.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn setup_stdout_is_returned_but_redacted_in_logs_and_nonzero_errors() -> Result<()> {
        let artifacts = tempfile::tempdir()?;
        let environment = synthetic_environment(artifacts.path())?;
        // script自体はsecretの完全値を含めず、stdoutの漏洩だけを検出する。
        let script = "printf 'private-%s' test-marker";
        let output = environment.run_command(Path::new("/bin/sh"), &["-c", script], true)?;
        assert_eq!(output.stdout, b"private-test-marker");
        let error = environment
            .run_command(
                Path::new("/bin/sh"),
                &["-c", "printf 'private-%s' test-marker; exit 7"],
                true,
            )
            .unwrap_err();
        assert!(
            matches!(&error, HarnessError::CommandFailed { status, stdout, .. }
            if status.code() == Some(7) && stdout == "<redacted>")
        );
        assert_secret_free(&error);
        assert_secret_free(error.to_string());
        let log = fs::read_to_string(artifacts.path().join("setup-commands.jsonl"))?;
        assert_secret_free(&log);
        for line in log.lines() {
            let record: Value = serde_json::from_str(line)?;
            assert_eq!(record["stdout"], "<redacted>");
        }
        // setup経路はraw stdout/stderr fileを作らない。
        assert_eq!(fs::read_dir(artifacts.path())?.count(), 1);
        let report = environment.cleanup()?;
        assert!(report.cleanup_success && report.root_cleanup_success);
        Ok(())
    }

    #[test]
    fn cli_runner_returns_nonzero_output_with_isolated_home_xdg_and_cwd() -> Result<()> {
        let artifacts = tempfile::tempdir()?;
        let environment = synthetic_environment(artifacts.path())?;
        let output = environment.run_cli(
            Path::new("/bin/sh"),
            &[
                "-c",
                "printf '%s\\n' \"$HOME\" \"$XDG_CONFIG_HOME\" \"$PWD\"; printf 'refused' >&2; exit 23",
            ],
        )?;
        assert_eq!(output.status.code(), Some(23));
        let expected = format!("{}\n", environment.root.display()).repeat(3);
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
        assert_eq!(output.stderr, b"refused");
        let log = fs::read_to_string(artifacts.path().join("setup-commands.jsonl"))?;
        let record: Value = serde_json::from_str(log.trim())?;
        assert_eq!(record["status"], 23);
        assert_eq!(record["env_clear"], true);
        assert!(environment.cleanup()?.cleanup_success);
        Ok(())
    }

    #[test]
    fn setup_deadline_kills_and_reaps_owned_child_without_logging_stdout() -> Result<()> {
        let artifacts = tempfile::tempdir()?;
        let environment = synthetic_environment(artifacts.path())?;
        let script = "trap '' TERM; printf 'private-%s' test-marker; while :; do :; done";
        let timeout = Duration::from_millis(100);
        let mut process = synthetic_process(&environment.root, "setup command", script)?;
        let started = Instant::now();
        let error = process.collect_output(timeout).unwrap_err();
        assert!(error.to_string().contains("deadline exceeded"));
        assert_secret_free(&error);
        assert!(started.elapsed() < timeout + EXIT_WAIT + EXIT_WAIT);
        assert!(process.child.try_wait()?.is_some());
        assert!(process.readers.is_empty());
        let error = environment
            .run_command_with_timeout(Path::new("/bin/sh"), &["-c", script], true, timeout)
            .unwrap_err();
        assert_secret_free(&error);
        let log = fs::read_to_string(artifacts.path().join("setup-commands.jsonl"))?;
        assert_secret_free(&log);
        let record: Value = serde_json::from_str(log.trim())?;
        assert_eq!(record["stdout"], "<redacted>");
        assert!(
            record["error"]
                .as_str()
                .unwrap()
                .contains("deadline exceeded")
        );
        assert_eq!(fs::read_dir(artifacts.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn setup_output_overflow_is_bounded_drained_and_rejected() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut process = synthetic_process(
            root.path(),
            "setup command",
            "i=0; while [ \"$i\" -lt 20000 ]; do printf 0123456789abcdef; printf fedcba9876543210 >&2; i=$((i + 1)); done",
        )?;
        let error = process.collect_output(SETUP_WAIT).unwrap_err();
        assert!(error.to_string().contains("output byte budget exceeded"));
        // 両pipeを上限後もdrainしなければこの成功exitまで到達しない。
        assert!(process.child.try_wait()?.unwrap().success());
        assert!(process.readers.is_empty());
        assert_eq!(
            process.stdout.lock().unwrap().len(),
            MAX_COMMAND_OUTPUT_BYTES + 1
        );
        assert_eq!(
            process.stderr.lock().unwrap().len(),
            MAX_COMMAND_OUTPUT_BYTES + 1
        );
        assert_eq!(fs::read_dir(root.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn setup_output_at_byte_limit_is_returned_without_truncation() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut process = synthetic_process(
            root.path(),
            "setup command",
            "i=0; while [ \"$i\" -lt 4096 ]; do printf 0123456789abcdef; i=$((i + 1)); done",
        )?;
        let output = process.collect_output(SETUP_WAIT)?;
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), MAX_COMMAND_OUTPUT_BYTES);
        assert!(
            output
                .stdout
                .chunks_exact(16)
                .all(|chunk| chunk == b"0123456789abcdef")
        );
        assert!(output.stderr.is_empty());
        Ok(())
    }

    #[test]
    fn failed_output_reader_rejects_successful_child_without_raw_error() -> Result<()> {
        struct FailedReader;
        impl Read for FailedReader {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("private-test-marker"))
            }
        }
        let root = tempfile::tempdir()?;
        let mut process = synthetic_process(root.path(), "setup command", "exit 0")?;
        process.readers.push(capture_stream(
            FailedReader,
            None,
            Arc::new(Mutex::new(Vec::new())),
            CaptureLimits::command_output(),
            None,
        ));
        let error = process.collect_output(SETUP_WAIT).unwrap_err();
        assert!(error.to_string().contains("output reader failed"));
        assert_secret_free(&error);
        assert_secret_free(error.to_string());
        assert!(process.child.try_wait()?.unwrap().success());
        Ok(())
    }

    #[test]
    fn unfinished_output_reader_has_bounded_join_and_is_not_success() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut process = synthetic_process(root.path(), "setup command", "exit 0")?;
        assert!(
            process
                .wait_until(Instant::now() + EXIT_WAIT)?
                .unwrap()
                .success()
        );
        // 子孫を残さず、pipe保持と同じ未完readerをchannelで決定的に再現する。
        let (release, pending) = std::sync::mpsc::channel::<()>();
        let (finished, completion) = std::sync::mpsc::channel();
        process.readers.push(thread::spawn(move || {
            let _ = pending.recv();
            let _ = finished.send(());
            Ok(())
        }));
        let timeout = Duration::from_millis(50);
        let started = Instant::now();
        let error = process.collect_output(timeout).unwrap_err();
        drop(release);
        completion.recv_timeout(EXIT_WAIT).unwrap();
        assert!(
            error
                .to_string()
                .contains("readers did not finish before deadline")
        );
        assert!(started.elapsed() < timeout + EXIT_WAIT);
        assert!(process.readers.is_empty());
        Ok(())
    }

    #[test]
    fn runtime_failure_still_reaps_live_server_and_survives_repeated_shutdown() -> Result<()> {
        let artifacts = tempfile::tempdir()?;
        let mut environment = synthetic_environment(artifacts.path())?;
        let mut runtime = synthetic_process(&environment.root, "runtime", "exit 7")?;
        assert_eq!(
            runtime
                .wait_until(Instant::now() + EXIT_WAIT)?
                .unwrap()
                .code(),
            Some(7)
        );
        environment.runtime = Some(runtime);
        let server = synthetic_process(
            &environment.root,
            "server",
            "trap 'exit 0' TERM; printf 'ready 127.0.0.1:12345\\n'; while :; do :; done",
        )?;
        server.wait_for_address("ready ", EXIT_WAIT)?;
        environment.server = Some(server);
        for _ in 0..2 {
            assert!(environment.shutdown().is_err());
            assert!(environment.runtime.is_none() && environment.server.is_none());
            assert!(matches!(
                environment.runtime_shutdown,
                WorkerProcessShutdownOutcome::Failed { .. }
            ));
            assert_eq!(
                environment.server_shutdown,
                WorkerProcessShutdownOutcome::Succeeded
            );
        }
        let root = environment.root.clone();
        assert!(environment.cleanup().is_err());
        assert!(!root.exists());
        let report: WorkerEnvironmentCleanupReport =
            serde_json::from_slice(&fs::read(artifacts.path().join("cleanup.json"))?)?;
        assert!(!report.cleanup_success);
        assert!(report.root_cleanup_success);
        assert!(report.cleanup_error.is_some());
        Ok(())
    }

    #[test]
    fn cleanup_and_drop_keep_process_failures_separate_from_root_cleanup() -> Result<()> {
        for explicit_cleanup in [false, true] {
            for (runtime_code, server_code) in [(0, 0), (7, 0), (0, 9), (7, 9)] {
                let artifacts = tempfile::tempdir()?;
                let mut environment = synthetic_environment(artifacts.path())?;
                for (name, code) in [("runtime", runtime_code), ("server", server_code)] {
                    let mut process = synthetic_process(
                        &environment.root,
                        name,
                        &format!("printf 'private-%s' test-marker; exit {code}"),
                    )?;
                    assert_eq!(
                        process
                            .wait_until(Instant::now() + EXIT_WAIT)?
                            .unwrap()
                            .code(),
                        Some(code)
                    );
                    if name == "runtime" {
                        environment.runtime = Some(process);
                    } else {
                        environment.server = Some(process);
                    }
                }
                let root = environment.root.clone();
                let expected_success = runtime_code == 0 && server_code == 0;
                if explicit_cleanup {
                    assert_eq!(environment.cleanup().is_ok(), expected_success);
                } else {
                    drop(environment);
                }
                let raw_report = fs::read_to_string(artifacts.path().join("cleanup.json"))?;
                assert_secret_free(&raw_report);
                let report: WorkerEnvironmentCleanupReport = serde_json::from_str(&raw_report)?;
                assert_eq!(report.cleanup_success, expected_success);
                assert_eq!(report.cleanup_error.is_none(), expected_success);
                assert!(report.root_cleanup_success);
                assert!(report.root_cleanup_error.is_none());
                assert!(!report.fixture_root_exists_after && !root.exists());
                for (outcome, code) in [
                    (report.runtime_shutdown, runtime_code),
                    (report.server_shutdown, server_code),
                ] {
                    if code == 0 {
                        assert_eq!(outcome, WorkerProcessShutdownOutcome::Succeeded);
                    } else {
                        assert!(matches!(
                            outcome,
                            WorkerProcessShutdownOutcome::Failed { .. }
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn shutdown_rejects_nonzero_exit_even_when_process_already_exited() -> super::Result<()> {
        let root = tempfile::tempdir()?;
        for code in [0, 7] {
            let mut command = std::process::Command::new("/bin/sh");
            command
                .env_clear()
                .current_dir(root.path())
                .args(["-c", &format!("exit {code}")]);
            let mut process = super::ManagedProcess::spawn(
                "already-exited",
                command,
                &root.path().join(format!("{code}.stdout")),
                &root.path().join(format!("{code}.stderr")),
            )?;
            // Reap first to deterministically exercise the initial try_wait branch.
            assert_eq!(process.child.wait()?.code(), Some(code));
            let result = process.shutdown(std::time::Duration::from_secs(1));
            if code == 0 {
                assert!(result?.success());
            } else {
                assert!(matches!(result, Err(super::HarnessError::Protocol(message))
                    if message.contains("did not complete graceful shutdown")));
            }
        }
        Ok(())
    }

    #[test]
    fn startup_address_waits_for_complete_valid_socket_record() {
        let record = "yoi-server listening on http://127.0.0.1:49123\n";
        for boundary in 0..record.len() {
            assert_eq!(parse_address_after(&record[..boundary], "on http://"), None);
        }
        assert_eq!(
            parse_address_after(record, "on http://").as_deref(),
            Some("127.0.0.1:49123")
        );
        assert_eq!(
            parse_address_after("on http://[::1]:12345\n", "on http://").as_deref(),
            Some("[::1]:12345")
        );
        for invalid in [
            "127",
            "127.0.0.1",
            "127.0.0.1:0",
            "hostname:123",
            "127.0.0.1:99999",
        ] {
            assert_eq!(
                parse_address_after(&format!("on http://{invalid}\n"), "on http://"),
                None
            );
        }
    }
}

#[cfg(test)]
mod response_diagnostic_tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn assert_secret_free(error: &HarnessError) {
        for diagnostic in [error.to_string(), format!("{error:?}")] {
            assert!(!diagnostic.contains("private-test-marker"), "{diagnostic}");
        }
        assert!(std::error::Error::source(error).is_none());
    }

    #[test]
    fn json_decode_errors_do_not_retain_rejected_fields_values_or_enum_names() {
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Document {
            #[allow(dead_code)]
            count: u64,
        }
        for raw in [
            r#"{"count":"private-test-marker"}"#,
            r#"{"count":1,"private-test-marker":true}"#,
        ] {
            let error: HarnessError = serde_json::from_str::<Document>(raw).unwrap_err().into();
            assert_secret_free(&error);
        }
        let raw = serde_json::json!({"kind":"private-test-marker"});
        let error: HarnessError = serde_json::from_value::<protocol::Event>(raw)
            .unwrap_err()
            .into();
        assert_secret_free(&error);
    }

    #[test]
    fn valid_json_contract_failures_do_not_retain_response_fields_or_values() -> Result<()> {
        let response: Value = serde_json::from_str(
            r#"{"status":"private-test-marker","items":[{"private-test-marker":"private-test-marker"}],"binding_id":{ "private-test-marker":true }}"#,
        )?;
        for error in [
            require_compatible_connection(&response).unwrap_err(),
            require_registered_runtime(&response, "runtime-test", "binding-test").unwrap_err(),
            require_empty_worker_list(&response).unwrap_err(),
            json_string(&response, "/binding_id").unwrap_err(),
            json_string(&response, "/workspace/workspace_id").unwrap_err(),
        ] {
            assert_secret_free(&error);
        }
        require_compatible_connection(&json!({"status":"compatible"}))?;
        require_registered_runtime(
            &json!({"items":[{"runtime_id":"runtime-test","management":{"binding":{"binding_id":"binding-test"}}}]}),
            "runtime-test",
            "binding-test",
        )?;
        require_empty_worker_list(&json!({"items":[]}))?;
        assert_eq!(
            json_string(&json!({"id":"worker-test"}), "/id")?,
            "worker-test"
        );
        Ok(())
    }

    #[test]
    fn http_failure_bodies_and_malformed_success_bodies_are_not_diagnostics() -> Result<()> {
        for (status, body) in [
            ("400 Bad Request", "private-test-marker"),
            ("200 OK", "private-test-marker"),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let address = listener.local_addr()?;
            let server = thread::spawn(move || -> std::io::Result<()> {
                let (mut connection, _) = listener.accept()?;
                connection.set_read_timeout(Some(Duration::from_secs(3)))?;
                let mut request = [0; 4096];
                connection.read(&mut request)?;
                write!(
                    connection,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
                Ok(())
            });
            let response = Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(3))
                .build()
                .unwrap()
                .get(format!("http://{address}"))
                .send()
                .unwrap();
            let error = decode_api_response(response, "test response").unwrap_err();
            server.join().unwrap()?;
            assert_secret_free(&error);
            if status.starts_with("400") {
                assert!(error.to_string().contains("HTTP 400"));
            }
        }
        Ok(())
    }
}
