//! Private Unix-socket cluster for tests run with `nix shell .#postgresql-test`.

use std::{
    env, fs,
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

use tempfile::TempDir;
use tokio::time;
use tokio_postgres::{Config, NoTls, config::SslMode};

const PORT: u16 = 5432; // Only names the socket; no TCP port is bound.
const OWNER: &str = "fixture_owner";
const DATABASE: &str = "fixture_db";
const ORIGINAL_DATA: &str = "data";
const POLL: Duration = Duration::from_millis(25);
const CONNECT: Duration = Duration::from_millis(500);
const READY: Duration = Duration::from_secs(10);
const CONTROL: Duration = Duration::from_secs(5);
// A requested clean stop includes writing and syncing the shutdown checkpoint.
// Give that I/O its own budget, separate from dispatching pg_ctl -W.
const CLEAN_EXIT: Duration = Duration::from_secs(20);

pub(crate) struct PgFixture {
    // Reap the foreground postmaster before TempDir removes its files.
    server: Option<OwnedChild>,
    dir: TempDir,
    data: &'static str,
    pg_ctl: PathBuf,
}

impl PgFixture {
    pub(crate) async fn start() -> Self {
        let mut fixture = tokio::task::spawn_blocking(Self::launch)
            .await
            .unwrap_or_else(|err| match err.try_into_panic() {
                Ok(panic) => std::panic::resume_unwind(panic),
                Err(err) => panic!("PostgreSQL fixture startup task failed: {err}"),
            });

        fixture.provision_database().await;
        fixture
    }

    async fn provision_database(&mut self) {
        let (client, connection) = self.wait_ready("postgres").await;

        let provision = time::timeout(READY, async {
            tokio::select! {
                result = client.batch_execute("CREATE DATABASE fixture_db") => {
                    result.map_err(|err| format!("{err:?}"))
                }
                result = connection => Err(format!("bootstrap connection closed: {result:?}")),
            }
        })
        .await;
        match provision {
            Ok(Ok(())) => (),
            Ok(Err(err)) => self.fail(&format!("creating {DATABASE}: {err}")),
            Err(_) => self.fail(&format!("creating {DATABASE} timed out after {READY:?}")),
        }
    }

    async fn wait_ready(
        &mut self,
        database: &str,
    ) -> (
        tokio_postgres::Client,
        tokio_postgres::Connection<tokio_postgres::Socket, tokio_postgres::tls::NoTlsStream>,
    ) {
        // Exercise real authentication, not just the presence of a socket or pidfile.
        let mut bootstrap = self.config();
        bootstrap.dbname(database);
        let deadline = time::Instant::now() + READY;
        loop {
            let attempt = deadline.min(time::Instant::now() + CONNECT);
            let why = match time::timeout_at(attempt, bootstrap.connect(NoTls)).await {
                Ok(Ok(connected)) => return connected,
                Ok(Err(err)) => format!("{err:?}"),
                Err(_) => "socket connection attempt timed out".into(),
            };
            match self.server.as_mut().unwrap().0.try_wait() {
                Ok(Some(status)) => self.fail(&format!("postgres exited ({status}); {why}")),
                Err(err) => self.fail(&format!("checking postgres status: {err}")),
                Ok(None) => {}
            }
            if time::Instant::now() >= deadline {
                self.fail(&format!(
                    "not ready after {READY:?}; last connection error: {why}"
                ));
            }
            time::sleep_until(deadline.min(time::Instant::now() + POLL)).await;
        }
    }

    #[allow(dead_code)]
    pub(crate) async fn restart(&mut self) {
        self.stop();
        self.start_postmaster();
        let _ = self.wait_ready(DATABASE).await;
    }

    fn start_postmaster(&mut self) {
        assert!(
            self.server.is_none(),
            "a postmaster already owns this endpoint"
        );
        self.server = Some(Self::launch_postmaster(
            &self.pg_ctl.with_file_name("postgres"),
            self.dir.path(),
            self.data,
        ));
    }

    pub(crate) fn config(&self) -> Config {
        let mut config = Config::new();
        config
            .host_path(self.dir.path())
            .port(PORT)
            .user(OWNER)
            .dbname(DATABASE)
            .ssl_mode(SslMode::Disable)
            .connect_timeout(CONNECT);
        config
    }

    pub(crate) fn stop(&mut self) {
        if let Err(err) = self.shutdown("fast", CLEAN_EXIT) {
            self.fail(&format!("graceful shutdown failed: {err}"));
        }
    }

    // Used only by the opt-in PG recovery E2E. Immediate shutdown aborts
    // sessions without a clean shutdown checkpoint, but reaps PG's children.
    #[allow(dead_code)]
    pub(crate) fn stop_immediately(&mut self) {
        assert!(self.server.is_some(), "no owned postmaster to stop");
        if let Err(err) = self.shutdown("immediate", CONTROL) {
            self.fail(&format!("immediate shutdown failed: {err}"));
        }
    }

    fn shutdown(&mut self, mode: &str, exit_timeout: Duration) -> Result<(), String> {
        let Some(mut server) = self.server.take() else {
            return Ok(());
        };
        if let Some(status) = server.0.try_wait().map_err(|err| err.to_string())? {
            return if mode == "immediate" {
                Err(format!("postgres exited before fault injection: {status}"))
            } else {
                Ok(())
            };
        }
        let dir = self.dir.path();
        let data = dir.join(self.data);
        // Don't let pg_ctl signal anything other than the child we still own.
        let pidfile = fs::read_to_string(data.join("postmaster.pid"))
            .map_err(|err| format!("reading postmaster.pid: {err}"))?;
        let pid = pidfile
            .lines()
            .next()
            .and_then(|pid| pid.parse::<u32>().ok());
        if pid != Some(server.0.id()) {
            return Err("postmaster.pid does not name the owned child".into());
        }
        let mut ctl = command(&self.pg_ctl, dir);
        // Wait on our own Child, not on pg_ctl's view of the pidfile.
        ctl.arg("-D").arg(data).args(["-m", mode, "-W", "stop"]);
        run(ctl, &dir.join("stop.log"), CONTROL)?;
        let status = server
            .wait_for(exit_timeout)
            .map_err(|err| format!("waiting for the owned postmaster to exit: {err}"))?;
        if !status.success() {
            return Err(format!("postgres exited during shutdown: {status}"));
        }
        Ok(())
    }

    fn launch() -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace-server must be under <workdir>/crates")
            .canonicalize()
            .expect("resolve Workdir for PostgreSQL fixture")
            // Keep the socket within sockaddr_un limits in nested worktrees.
            .join("target");
        fs::create_dir_all(&root).expect("create ignored PostgreSQL fixture root");
        let dir = tempfile::Builder::new()
            .prefix(".pg-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&root)
            .unwrap_or_else(|err| panic!("create PostgreSQL fixture in {}: {err}", root.display()));
        let path = dir.path();
        let metadata = fs::metadata(path).expect("stat PostgreSQL fixture directory");
        assert!(
            metadata.uid() != 0,
            "run the PostgreSQL fixture as a non-root user",
        );
        assert_eq!(
            metadata.permissions().mode() & 0o777,
            0o700,
            "fixture directory must be private",
        );
        let socket = path.join(format!(".s.PGSQL.{PORT}"));
        assert!(
            socket.as_os_str().as_encoded_bytes().len() < 104,
            "PostgreSQL fixture socket path is too long: {}; use a shorter Workdir path",
            socket.display(),
        );
        let search_path = env::var_os("PATH").unwrap_or_default();
        let postgres = env::split_paths(&search_path)
            .filter(|dir| dir.is_absolute())
            .filter_map(|dir| dir.join("postgres").canonicalize().ok())
            .find(|path| {
                fs::metadata(path)
                    .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            })
            .expect("PostgreSQL 17 not found on PATH; use `nix shell .#postgresql-test`");
        let bin = postgres.parent().unwrap();
        let sibling = |name: &str| {
            let binary = bin.join(name);
            assert_eq!(
                binary.canonicalize().ok().as_deref(),
                Some(binary.as_path()),
                "missing or redirected PostgreSQL sibling: {}",
                binary.display(),
            );
            binary
        };
        let initdb = sibling("initdb");
        let pg_ctl = sibling("pg_ctl");
        let mut version = command(&postgres, path);
        version.arg("--version");
        let version = run(version, &path.join("version.log"), CONTROL)
            .unwrap_or_else(|err| panic!("PostgreSQL fixture version check: {err}"));
        assert!(
            version
                .trim()
                .strip_prefix("postgres (PostgreSQL) 17.")
                .and_then(|rest| rest.split_whitespace().next())
                .is_some_and(|minor| minor.bytes().all(|byte| byte.is_ascii_digit())),
            "expected PostgreSQL 17.x from `nix shell .#postgresql-test`, got {version:?} from {}",
            postgres.display(),
        );

        Self::initdb(&initdb, path, ORIGINAL_DATA);
        let server = Self::launch_postmaster(&postgres, path, ORIGINAL_DATA);
        Self {
            server: Some(server),
            dir,
            data: ORIGINAL_DATA,
            pg_ctl,
        }
    }

    fn initdb(initdb: &Path, path: &Path, data: &str) {
        let mut init = command(initdb, path);
        // Trust is confined to a socket in the owner-only directory. TCP is disabled below.
        init.arg("-D").arg(path.join(data)).args([
            "--username",
            OWNER,
            "--auth-local=trust",
            "--auth-host=reject",
            "--no-locale",
            "--encoding=UTF8",
        ]);
        run(init, &path.join("initdb.log"), Duration::from_secs(30)).unwrap_or_else(|err| {
            panic!("PostgreSQL fixture initdb failed (run as non-root): {err}")
        });
    }

    fn launch_postmaster(postgres: &Path, path: &Path, data: &str) -> OwnedChild {
        let socket_dir = path
            .to_str()
            .expect("PostgreSQL fixture path must be UTF-8");
        // unix_socket_directories is a comma-separated GUC list.
        let socket_dir = format!("\"{}\"", socket_dir.replace('"', "\"\""));

        let mut start = command(postgres, path);
        start
            .arg("-D")
            .arg(path.join(data))
            .arg("-k")
            .arg(socket_dir)
            .arg("-p")
            .arg(PORT.to_string())
            .args([
                "-c",
                "listen_addresses=",
                "-c",
                "unix_socket_permissions=0700",
            ]);
        OwnedChild::spawn(&mut start, &path.join("postgres.log"))
            .unwrap_or_else(|err| panic!("PostgreSQL fixture could not launch {start:?}: {err}"))
    }

    fn fail(&self, why: &str) -> ! {
        let log = self.dir.path().join("postgres.log");
        panic!(
            "PostgreSQL fixture at {}: {why}\npostgres log tail:\n{}",
            self.dir.path().display(),
            tail(&log),
        );
    }
}

// The archive and both endpoints come only from owned fixtures. These helpers
// never read environment-based PG connection settings or invoke a shell.
#[allow(dead_code)]
impl PgFixture {
    pub(crate) fn backup(&self) -> PgBackup {
        let dir = tempfile::Builder::new()
            .prefix(".pg-backup-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(self.dir.path().parent().unwrap())
            .unwrap();
        let archive = dir.path().join("fixture.dump");
        let mut dump = self.database_command("pg_dump", dir.path());
        dump.args(["--format=custom", "--file"]).arg(&archive);
        run(dump, &archive.with_extension("log"), READY)
            .unwrap_or_else(|err| self.fail(&format!("pg_dump: {err}")));
        PgBackup {
            dir,
            source: self.dir.path().to_owned(),
        }
    }

    pub(crate) fn restore(&self, backup: &PgBackup) {
        assert_ne!(
            self.dir.path(),
            backup.source,
            "restore requires a separate fixture"
        );
        self.restore_archive(backup);
    }

    /// Stop A and restore its logical dump into a fresh initdb B on the very
    /// same socket directory (including its inode), port, and database name.
    pub(crate) async fn start_logical_replacement(
        &mut self,
        backup: &PgBackup,
        before_restore: impl AsyncFnOnce(),
    ) {
        const REPLACEMENT_DATA: &str = "replacement-data";
        assert_eq!(self.dir.path(), backup.source);
        assert_eq!(self.data, ORIGINAL_DATA);
        self.stop();
        let path = self.dir.path().to_owned();
        let initdb = self.pg_ctl.with_file_name("initdb");
        assert!(
            !path.join(REPLACEMENT_DATA).exists(),
            "replacement cluster must be new"
        );
        tokio::task::spawn_blocking(move || Self::initdb(&initdb, &path, REPLACEMENT_DATA))
            .await
            .unwrap();
        self.data = REPLACEMENT_DATA;
        self.start_postmaster();
        self.provision_database().await;
        before_restore().await;
        self.restore_archive(backup);
    }

    /// Reopen A's untouched PGDATA, not a copy or a restore of it.
    pub(crate) async fn restart_original(&mut self) {
        self.stop();
        self.data = ORIGINAL_DATA;
        self.start_postmaster();
        let _ = self.wait_ready(DATABASE).await;
    }

    fn restore_archive(&self, backup: &PgBackup) {
        let mut restore = self.database_command("pg_restore", self.dir.path());
        // Never use --clean; restore transactionally into a newly provisioned DB.
        restore
            .args(["--single-transaction", "--exit-on-error"])
            .arg(backup.dir.path().join("fixture.dump"));
        run(restore, &self.dir.path().join("restore.log"), READY)
            .unwrap_or_else(|err| self.fail(&format!("pg_restore: {err}")));
    }

    fn database_command(&self, name: &str, home: &Path) -> Command {
        let binary = self.pg_ctl.with_file_name(name);
        assert_eq!(
            binary.canonicalize().ok().as_deref(),
            Some(binary.as_path())
        );
        database_tool_command(&binary, self.dir.path(), home)
            .unwrap_or_else(|err| self.fail(&format!("isolating {name}: {err}")))
    }
}

// Unlike tokio-postgres host_path, libpq's --host is a host list. Reject
// ambiguous paths before constructing a runnable command or touching files.
#[allow(dead_code)]
pub(crate) fn database_tool_command(
    binary: &Path,
    socket: &Path,
    home: &Path,
) -> io::Result<Command> {
    if !socket.is_absolute() || socket.as_os_str().as_encoded_bytes().contains(&b',') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "PostgreSQL CLI requires one absolute socket directory without commas",
        ));
    }
    let passfile = home.join("empty.pgpass");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&passfile)?;
    let mut cmd = command(binary, home);
    // --no-password disables prompting, not libpq's password-file search.
    cmd.env("HOME", home)
        .env("PGPASSFILE", passfile)
        .arg("--no-password")
        .arg("--host")
        .arg(socket)
        .arg("--port")
        .arg(PORT.to_string())
        .args(["--username", OWNER, "--dbname", DATABASE]);
    Ok(cmd)
}

pub(crate) struct PgBackup {
    dir: TempDir,
    source: PathBuf,
}

impl Drop for PgFixture {
    fn drop(&mut self) {
        // On panic or the async watchdog, attempt the same owned shutdown.
        // OwnedChild still kills and reaps on shutdown errors. Do not panic twice.
        if let Err(err) = self.shutdown("fast", CONTROL) {
            eprintln!("PostgreSQL fixture shutdown during cleanup: {err}");
        }
    }
}

fn command(binary: &Path, dir: &Path) -> Command {
    let mut cmd = Command::new(binary);
    cmd.current_dir(dir)
        .env_clear()
        .env("LC_ALL", "C")
        .env("TMPDIR", dir)
        .stdin(Stdio::null());
    cmd
}

fn run(mut cmd: Command, log: &Path, limit: Duration) -> Result<String, String> {
    let mut child =
        OwnedChild::spawn(&mut cmd, log).map_err(|err| format!("launching {cmd:?}: {err}"))?;
    let status = child.wait_for(limit);
    drop(child);
    match status {
        Ok(status) if status.success() => Ok(tail(log)),
        Ok(status) => Err(format!("{cmd:?} exited ({status})\n{}", tail(log))),
        Err(err) => Err(format!("waiting for {cmd:?}: {err}\n{}", tail(log))),
    }
}

fn tail(path: &Path) -> String {
    const LIMIT: u64 = 8192;
    let read = || -> io::Result<String> {
        let mut file = fs::File::open(path)?;
        file.seek(SeekFrom::Start(
            file.metadata()?.len().saturating_sub(LIMIT),
        ))?;
        let mut bytes = Vec::new();
        file.take(LIMIT).read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    };
    read().unwrap_or_else(|err| format!("could not read {}: {err}", path.display()))
}

struct OwnedChild(Child);

impl OwnedChild {
    fn spawn(cmd: &mut Command, log: &Path) -> io::Result<Self> {
        let file = fs::File::create(log)?;
        cmd.stdout(file.try_clone()?).stderr(file).spawn().map(Self)
    }

    fn wait_for(&mut self, limit: Duration) -> io::Result<ExitStatus> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("timed out after {limit:?}"),
                ));
            }
            thread::sleep(POLL.min(remaining));
        }
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
