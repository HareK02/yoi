//! Version and identity boundary for the dedicated PostgreSQL catalog.
//! Both Server startup and offline hosting setup must pass this boundary
//! before issuing catalog operations. Normal operation is blocked until
//! Workspace startup and deletion execution can use the same authority.

use std::{
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};

use tokio_postgres::{Config, GenericClient, Row, Transaction, config::SslMode};
use uuid::Uuid;

use super::{AUTHORITY_SCHEMA, PROOF_SCHEMA, PgPool, PostgresProofStore, unavailable};

#[path = "sqlite_admin_import.rs"]
mod sqlite_admin_import;
#[path = "sqlite_workspace_import.rs"]
mod sqlite_workspace_import;
use crate::{
    Error, Result,
    db_executor::{DbExecutor, DbExecutorLimits},
    server::ServerConfig,
    store::{WorkspaceRecord, WorkspaceRuntimeBinding, validate_identifier},
    workspace_drive_host::reject_symlink_ancestors,
};
#[path = "postgres_host_handoff.rs"]
mod host_handoff;
use host_handoff::Handoff;
pub use sqlite_workspace_import::SqliteImport;

// v25 distinguishes imported audit history from PostgreSQL ownership evidence.
// v26 retains the legacy Ticket assets and nonauthorizing SSH create archives.
// v27 retains legacy Subject deletion evidence and rejects unadopted fences.
// v28 retains Passkey ceremony state and addition results without API cutover.
// v29 guards imported SSH key holds and legacy Restore requests.
// v30 retains SQLite launch policy and logical Workspace-config grant state.
// v31 retains Worker and Runtime diagnostics, removal receipts and opaque Ticket metadata.
// v32 adds offline Worker lifecycle scan offers and the fixed delivery ledger.
// v33 preserves Workdir removal provenance before any recovery can claim it.
pub(in crate::worker_source::runtime_request) const VERSION: i32 = 33;
const PLUGIN_SERVICE_SCHEMA: &str = include_str!("postgres_plugin_service.sql");
const PLUGIN_SERVICE_DELIVERY_SCHEMA: &str = include_str!("postgres_plugin_service_delivery.sql");
const PLUGIN_DATA_SCHEMA: &str = include_str!("postgres_plugin_data.sql");
const PLUGIN_LEDGER_SCHEMA: &str = crate::plugin_receipt::postgres::SCHEMA_SQL;
const PLUGIN_CATALOG_SCHEMA: &str = include_str!("postgres_plugin_catalog.sql");
const REMOVE_WORKER_DELETION_FINGERPRINTS: &str =
    "ALTER TABLE yoi_catalog.worker_removal_operations
    DROP COLUMN worker_observation_fingerprint, DROP COLUMN completion_fingerprint";
const DEVICE_LOGIN_SCHEMA: &str = include_str!("postgres_device_login.sql");
const SQLITE_HISTORY_SCHEMA: &str = concat!(
    include_str!("postgres_legacy_job_history.sql"),
    "\n",
    include_str!("postgres_legacy_job_recovery.sql"),
    "\n",
    include_str!("postgres_legacy_notification_history.sql")
);
const STARTUP_SCHEMA: &str = include_str!("postgres_catalog_v1.sql");
const WORKSPACE_BOOTSTRAP_SCHEMA: &str = include_str!("postgres_catalog_v2.sql");
const TICKET_CREATION_SCHEMA: &str = include_str!("postgres_catalog_v3.sql");
const TICKET_UPDATES_SCHEMA: &str = include_str!("postgres_catalog_v4.sql");
const WORKER_RETENTION_SCHEMA: &str = include_str!("postgres_catalog_v5.sql");
const WORKER_AUTHORITY_SCHEMA: &str = include_str!("postgres_catalog_v6.sql");
const LEGACY_WORKER_EVIDENCE_SCHEMA: &str = include_str!("postgres_catalog_v7.sql");
const OPTIONAL_LAUNCH_BINDING_SCHEMA: &str = include_str!("postgres_catalog_v8.sql");
const WORKDIR_SCHEMA: &str = include_str!("postgres_workdir_schema.sql");
const LEGACY_WORKER_RETIREMENT_SCHEMA: &str = include_str!("postgres_catalog_v10.sql");
const DRIVE_AND_SUBJECT_SCHEMA: &str = concat!(
    include_str!("postgres_catalog_v11.sql"),
    "\n",
    include_str!("postgres_subject_policy.sql"),
    "\n",
    include_str!("postgres_feature_worker_launch.sql"),
    "\n",
    include_str!("postgres_subject_lifecycle.sql"),
    "\n",
    include_str!("postgres_subject_plugin_read.sql")
);
const DRIVE_AUDIT_WATERMARK_SCHEMA: &str = include_str!("postgres_catalog_v12.sql");
const TICKET_CLASSIFICATION_SCHEMA: &str = include_str!("postgres_catalog_v13.sql");
const LOCAL_SHARED_STORES: &str = concat!(
    include_str!("postgres_flow_sources.sql"),
    "\n",
    include_str!("postgres_runtime_enrollment.sql"),
    "\n",
    include_str!("postgres_config_adoption.sql"),
    "\n",
    include_str!("postgres_repository_access.sql")
);
pub(super) const BACKEND_JOB_SCHEMA: &str = include_str!("postgres_backend_jobs.sql");
const JOB_SETTLEMENT_SCHEMA: &str = concat!(
    include_str!("postgres_backend_job_settlement.sql"),
    "
",
    include_str!("postgres_recording_input.sql")
);
const ACCOUNT_REMOVAL_DISPATCH_SCHEMA: &str = include_str!("postgres_catalog_v14.sql");
const MERGE_REQUEST_SCHEMA_V15: &str = concat!(
    include_str!("postgres_mr_schema.sql"),
    "\n",
    include_str!("postgres_mr_notifications.sql")
);
const IMPLEMENTATION_RESULT_SCHEMA_V16: &str = include_str!("postgres_implementation_result.sql");
const EXTERNAL_WORKDIR_SCHEMA: &str = include_str!("postgres_external_workdir_schema.sql");
const EXTERNAL_WORKDIR_AUDIT: &str = include_str!("postgres_external_grant_audit.sql");
const LEGACY_ASSET_ARCHIVE_SCHEMA: &str = include_str!("postgres_legacy_asset_archives.sql");
const SUBJECT_DELETION_ARCHIVE_SCHEMA: &str = include_str!("postgres_legacy_subject_deletions.sql");
const LEGACY_OPERATION_FENCES_SCHEMA: &str = include_str!("postgres_legacy_operation_fences.sql");
const LAUNCH_CONFIG_GRANTS_SCHEMA: &str = include_str!("postgres_launch_config_grants.sql");
const TICKET_RAW_METADATA_SCHEMA: &str = include_str!("postgres_ticket_raw_metadata.sql");
const REMOVAL_RECEIPT_ARCHIVE_SCHEMA: &str = include_str!("postgres_legacy_removal_receipts.sql");
const DIAGNOSTIC_ARCHIVE_SCHEMA: &str =
    include_str!("postgres_worker_runtime_diagnostic_archives.sql");
const PASSKEY_CEREMONY_SCHEMA: &str = include_str!("postgres_passkey_ceremonies.sql");
const WORKER_LIFECYCLE_NOTIFICATION_SCHEMA: &str =
    include_str!("postgres_worker_lifecycle_notifications.sql");
const AUDIT_PROVENANCE_SCHEMA: &str = include_str!("postgres_audit_provenance.sql");
// Scope this lock to cooperative initialize/open, not normal updates.
const CATALOG_LOCK: i64 = 0x596f69436174616c;

#[derive(Clone, Copy)]
pub struct CatalogEndpoint<'a> {
    pub socket_dir: &'a Path,
    pub port: u16,
    pub database: &'a str,
    pub user: &'a str,
    pub catalog_id: Uuid,
}

#[derive(Clone, Copy)]
pub enum OpenCatalog {
    /// The caller must separately provision an empty, dedicated database.
    /// This mode never creates a database or a role.
    InitializeEmpty,
    Existing,
}

pub struct PostgresCatalog {
    authority: PostgresProofStore,
    pub(super) drive: Option<super::drive::DrivePlacement>,
    pub(super) native_subjects: Option<super::subject_policy::NativeSubjectPlacement>,
    #[cfg(test)]
    job_preflight_pause: std::sync::Mutex<Option<JobPreflightPause>>,
}

#[cfg(test)]
#[path = "postgres_catalog_provider_tests.rs"]
mod provider_tests;

#[cfg(test)]
struct JobPreflightPause {
    reached: tokio::sync::oneshot::Sender<crate::backend_job::BackendJobAttemptRecord>,
    resume: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
impl PostgresCatalog {
    /// Order a test mutation after claim commit but before any create reservation.
    pub(crate) fn pause_next_job_preflight(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<crate::backend_job::BackendJobAttemptRecord>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (reached, observed) = tokio::sync::oneshot::channel();
        let (release, resume) = tokio::sync::oneshot::channel();
        let mut pause = self.job_preflight_pause.lock().unwrap();
        assert!(pause.is_none());
        *pause = Some(JobPreflightPause { reached, resume });
        (observed, release)
    }

    pub(crate) async fn reach_job_preflight(
        &self,
        attempt: &crate::backend_job::BackendJobAttemptRecord,
    ) {
        let pause = self.job_preflight_pause.lock().unwrap().take();
        if let Some(pause) = pause {
            let _ = pause.reached.send(attempt.clone());
            let _ = pause.resume.await;
        }
    }
}

/// The existing Host FeatureStorage placement, not a feature's payload path.
/// Isolated PG supplies it only after verifying the existing cutover binding.
pub(super) struct HostFeaturePlacement {
    root: PathBuf,
    data_directory: String,
    feature_directory: String,
    storage: crate::FeatureStorage,
    handoff: Option<Handoff>,
    executor: OnceLock<Option<DbExecutor>>,
}

fn misplaced_feature_storage() -> Error {
    Error::Config(
        "native Feature storage requires the catalog's bound physical Server data root".into(),
    )
}

fn directory_identity(path: &Path) -> Result<String> {
    reject_symlink_ancestors(path)?;
    let metadata = std::fs::metadata(path).map_err(|_| misplaced_feature_storage())?;
    Ok(format!("{}:{}", metadata.dev(), metadata.ino()))
}

pub(super) fn feature_storage_root(data_root: &Path) -> PathBuf {
    ServerConfig::server_data_root_for_data_dir(data_root).join("feature-storage")
}

impl HostFeaturePlacement {
    pub(super) fn new(root: PathBuf) -> Result<Self> {
        if !root.is_absolute() || root.canonicalize()? != root {
            return Err(misplaced_feature_storage());
        }
        reject_symlink_ancestors(&root)?;
        let legacy_database = ServerConfig::server_database_path_for_data_dir(&root);
        let storage = crate::FeatureStorage::for_server_database(&legacy_database)?;
        Ok(Self {
            data_directory: directory_identity(&root)?,
            feature_directory: directory_identity(&feature_storage_root(&root))?,
            root,
            storage,
            handoff: None,
            executor: OnceLock::new(),
        })
    }

    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    fn legacy_catalog_path(&self) -> PathBuf {
        ServerConfig::server_database_path_for_data_dir(&self.root)
    }

    fn verify_physical_directories(&self) -> Result<()> {
        if directory_identity(&self.root)? != self.data_directory
            || directory_identity(&feature_storage_root(&self.root))? != self.feature_directory
        {
            return Err(misplaced_feature_storage());
        }
        Ok(())
    }

    pub(super) fn verify_directories(&self) -> Result<()> {
        self.verify_physical_directories()?;
        if Handoff::read(self)?.as_ref() != self.handoff.as_ref() {
            return Err(Error::Config(
                "native Feature storage Host catalog transfer changed".into(),
            ));
        }
        if let Some(handoff) = &self.handoff {
            return handoff.check_source(self);
        }
        // Non-transferred placements never share a root with a visible legacy
        // authority. No SQLite open is needed in either serving mode.
        match std::fs::symlink_metadata(self.legacy_catalog_path())
        {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(Error::Config(
                "park the stopped SQLite Server database before opening native Feature storage on PostgreSQL".into(),
            )),
        }
    }

    fn verify_retained_import_source(
        &self,
        source: &crate::sqlite_import_files::SealedCopy,
        owner: &crate::sqlite_import_files::SealedCopy,
    ) -> Result<()> {
        self.verify_physical_directories()?;
        if source.original() != self.legacy_catalog_path() {
            return Err(Error::Config(
                "native Feature storage requires --source at the canonical legacy catalog path"
                    .into(),
            ));
        }
        if owner.original() != feature_storage_root(&self.root).join(".owner.sqlite") {
            return Err(misplaced_feature_storage());
        }
        self.storage.verify_captured_host_catalog(
            &owner.read_sealed()?,
            &source.read_sealed()?,
            source.device_inode(),
        )?;
        Ok(())
    }

    pub(super) fn binding(&self) -> (String, String) {
        (self.data_directory.clone(), self.feature_directory.clone())
    }

    fn require_empty_drive_storage(&self) -> Result<()> {
        let blobs = self.root.join("drives");
        reject_symlink_ancestors(&blobs)?;
        for path in [feature_storage_root(&self.root), blobs] {
            match std::fs::read_dir(path) {
                Ok(mut items) => {
                    if items.next().is_some() {
                        return Err(Error::Config(
                            "A new PostgreSQL catalog cannot adopt pre-existing Drive storage"
                                .into(),
                        ));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    #[cfg(all(feature = "test-support", feature = "postgres-catalog-validation"))]
    pub(super) fn verify_cutover_source(&self, snapshot: &Path) -> Result<()> {
        let original = ServerConfig::server_database_path_for_data_dir(&self.root);
        reject_symlink_ancestors(snapshot.parent().ok_or_else(misplaced_feature_storage)?)?;
        self.storage
            .verify_host_catalog_snapshot(&original, snapshot)?;
        Ok(())
    }

    pub(super) fn executor(&self) -> Result<DbExecutor> {
        self.executor
            .get_or_init(|| {
                DbExecutor::new(DbExecutorLimits {
                    workers: std::num::NonZeroUsize::new(2).unwrap(),
                    queued: std::num::NonZeroUsize::new(16).unwrap(),
                })
                .ok()
            })
            .clone()
            .ok_or(Error::DbExecutorUnavailable)
    }

    /// Obtain the FeatureStorage scope after checking the cutover fence with
    /// `verify_directories`. This does not touch any feature's payload paths.
    pub(super) fn workspace_storage(
        &self,
        workspace: &str,
    ) -> Result<crate::WorkspaceFeatureStorage> {
        self.storage.workspace(workspace).map_err(Error::from)
    }
}

impl CatalogEndpoint<'_> {
    fn connection_config(&self) -> Result<Config> {
        let invalid = || Error::Config("invalid dedicated PostgreSQL catalog endpoint".into());
        if !self.socket_dir.is_absolute()
            || self.port == 0
            || self.user.trim().is_empty()
            || self.database.trim().is_empty()
            || matches!(self.database, "postgres" | "template0" | "template1")
            || self.catalog_id.is_nil()
        {
            return Err(invalid());
        }
        let directory = std::fs::symlink_metadata(self.socket_dir).map_err(|_| invalid())?;
        if !directory.is_dir() || directory.permissions().mode() & 0o077 != 0 {
            return Err(invalid());
        }

        let mut config = Config::new();
        config
            .host_path(self.socket_dir)
            .port(self.port)
            .user(self.user)
            .dbname(self.database)
            .ssl_mode(SslMode::Disable)
            // Do not inherit the role's search_path. Built-ins still resolve
            // in pg_catalog first, and temp relations sort after the catalog.
            .options("-c search_path=yoi_catalog,pg_temp");
        Ok(config)
    }
}

// Offline commands open only the catalog. A serving process must match the
// configured physical feature root (including the absence of a binding).
enum DriveStartup {
    Offline,
    Serve(Option<Arc<HostFeaturePlacement>>),
}

impl PostgresCatalog {
    /// Trusted Host CLI read of the current materialized config. Unlike normal
    /// opening, this never initializes, upgrades, binds placement or recovers
    /// work. The catalog identity and the config tree share one read snapshot.
    pub async fn read_host_workspace_config(
        endpoint: CatalogEndpoint<'_>,
        workspace: &str,
    ) -> Result<crate::config_source::WorkspaceConfigState> {
        let pool = PgPool::new(endpoint.connection_config()?, 1, Duration::from_secs(8))?;
        let id = endpoint.catalog_id.to_string();
        pool.transact(async |tx| {
            tx.batch_execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
                .await
                .map_err(unavailable)?;
            check_catalog(tx, &id).await?;
            super::workspace_bootstrap::read_config_snapshot(tx, workspace).await
        })
        .await
    }

    pub async fn open(endpoint: CatalogEndpoint<'_>, mode: OpenCatalog) -> Result<Self> {
        Self::open_with_drive(endpoint, mode, DriveStartup::Offline).await
    }

    pub async fn open_for_serve(
        endpoint: CatalogEndpoint<'_>,
        mode: OpenCatalog,
        drive_root: Option<PathBuf>,
    ) -> Result<Self> {
        let host = match drive_root {
            Some(root) => {
                let socket_dir = endpoint.socket_dir.to_owned();
                let database = endpoint.database.to_owned();
                let user = endpoint.user.to_owned();
                let port = endpoint.port;
                let catalog_id = endpoint.catalog_id;
                Some(
                    DbExecutor::shared()
                        .run(move || {
                            let mut host = HostFeaturePlacement::new(root)?;
                            if let Some(handoff) = Handoff::read(&host)? {
                                if matches!(mode, OpenCatalog::InitializeEmpty) {
                                    return Err(Error::Config(
                                        "cannot initialize a transferred Host storage root".into(),
                                    ));
                                }
                                handoff.require_ready(
                                    &host,
                                    CatalogEndpoint {
                                        socket_dir: &socket_dir,
                                        port,
                                        database: &database,
                                        user: &user,
                                        catalog_id,
                                    },
                                )?;
                                host.handoff = Some(handoff);
                            }
                            host.verify_directories()?;
                            if matches!(mode, OpenCatalog::InitializeEmpty) {
                                host.require_empty_drive_storage()?;
                            }
                            Ok::<_, Error>(Arc::new(host))
                        })
                        .await?,
                )
            }
            None => None,
        };
        Self::open_with_drive(endpoint, mode, DriveStartup::Serve(host)).await
    }

    async fn open_with_drive(
        endpoint: CatalogEndpoint<'_>,
        mode: OpenCatalog,
        drive: DriveStartup,
    ) -> Result<Self> {
        let config = endpoint.connection_config()?;
        let id = endpoint.catalog_id.to_string();
        let mut catalog = Self {
            authority: PostgresProofStore::new(config, 4, Duration::from_secs(8))?,
            drive: None,
            native_subjects: None,
            #[cfg(test)]
            job_preflight_pause: Default::default(),
        };
        if let DriveStartup::Serve(Some(host)) = &drive {
            catalog.authority.0.physical_database =
                host.handoff.as_ref().map(Handoff::physical_database);
        }
        catalog
            .pool()
            .transact(async |tx| {
                tx.query_one("SELECT pg_advisory_xact_lock($1)", &[&CATALOG_LOCK])
                    .await
                    .map_err(unavailable)?;
                match mode {
                    OpenCatalog::Existing => migrate_catalog(tx, &id).await?,
                    OpenCatalog::InitializeEmpty => initialize_catalog(tx, &id).await?,
                }
                if let DriveStartup::Serve(host) = &drive {
                    // Bind an empty root in the initialization transaction;
                    // reopening (including migration) can only verify it.
                    super::drive::check_startup_placement(tx, host.as_deref(), mode).await?;
                }
                Ok(())
            })
            .await?;
        catalog.authority.0.catalog_identity = Some(id);
        if let DriveStartup::Serve(Some(host)) = drive {
            catalog.attach_feature_storage(host);
        }
        Ok(catalog)
    }

    pub(crate) fn with_local_runtime_bindings_only(mut self) -> Self {
        self.authority.0.local_runtime_bindings_only = true;
        self
    }

    pub(super) fn pool(&self) -> &PgPool {
        &self.authority.0
    }

    pub async fn setup_hosting_admin(
        &self,
        handle: &str,
        create_user: bool,
    ) -> Result<crate::store::HostingAdminSetup> {
        if create_user {
            self.authority.setup_new_hosting_admin(handle).await
        } else {
            self.authority.setup_existing_hosting_admin(handle).await
        }
    }

    pub(in crate::worker_source::runtime_request) fn authority(&self) -> &PostgresProofStore {
        &self.authority
    }

    pub(crate) async fn list_workspaces(&self) -> Result<Vec<WorkspaceRecord>> {
        self.pool()
            .transact(async |tx| {
                let rows = tx.query(
                    "SELECT workspace_id, owner_account_id, display_name, state, created_at, updated_at
                     FROM workspaces ORDER BY workspace_id COLLATE \"C\"",
                    &[],
                ).await.map_err(unavailable)?;
                rows.into_iter().map(read_workspace).collect()
            })
            .await
    }

    pub(crate) async fn list_visible_workspaces(
        &self,
        account: &str,
        limit: usize,
    ) -> Result<Vec<WorkspaceRecord>> {
        let limit = limit.clamp(1, 200) as i64;
        self.pool()
            .transact(async |tx| {
                // One statement observes both membership authority and returned rows.
                // Match workspace_members::access, including its pending-account gate.
                tx.query(
                    "SELECT w.workspace_id, w.owner_account_id, w.display_name, w.state,
                            w.created_at, w.updated_at
                     FROM workspaces w JOIN accounts a ON a.account_id = $1 AND a.kind = 'user'
                     WHERE w.state = 'active' AND (w.owner_account_id = $1 OR EXISTS (
                         SELECT 1 FROM workspace_members m
                         WHERE m.workspace_id = w.workspace_id AND m.account_id = $1
                     )) AND NOT EXISTS (
                         SELECT 1 FROM users u JOIN user_activations p USING (user_id)
                         WHERE u.account_id = $1
                     ) ORDER BY w.workspace_id COLLATE \"C\" LIMIT $2",
                    &[&account, &limit],
                )
                .await
                .map_err(unavailable)?
                .into_iter()
                .map(read_workspace)
                .collect()
            })
            .await
    }

    pub(crate) async fn list_startup_bindings(
        &self,
        workspace: &str,
    ) -> Result<Vec<WorkspaceRuntimeBinding>> {
        validate_identifier("workspace_id", workspace)?;
        self.pool()
            .transact(async |tx| {
                tx.query(
                    "SELECT workspace_id, runtime_id, display_name, base_url, public_key,
                        public_key_fingerprint, binding_id, authentication_mode,
                        created_at, updated_at, revoked_at
                 FROM workspace_runtime_bindings
                 WHERE workspace_id = $1 AND revoked_at IS NULL
                   AND NOT EXISTS (SELECT 1 FROM legacy_workspace_runtime_bindings l
                       WHERE l.workspace_id=workspace_runtime_bindings.workspace_id
                         AND l.runtime_id=workspace_runtime_bindings.runtime_id AND NOT l.reauthorized)
                   AND NOT EXISTS (SELECT 1 FROM legacy_runtime_removal_operations r
                       WHERE r.runtime_id=workspace_runtime_bindings.runtime_id
                         AND r.state IN ('pending','cleanup_pending'))
                 ORDER BY runtime_id COLLATE \"C\"",
                    &[&workspace],
                )
                .await
                .map_err(unavailable)?
                .into_iter()
                .map(super::binding::read_binding)
                .collect()
            })
            .await
    }

    /// A pinned removal is a denial fence, never a resume instruction. Check
    /// saved scope, input and completion evidence before relying on the fence.
    pub(crate) async fn validate_retained_subject_deletions(&self) -> Result<()> {
        self.pool().transact(async |tx| {
            let inconsistent: bool = tx.query_one(
                "SELECT EXISTS (
                    SELECT 1 FROM legacy_subject_deletion_workers w
                    LEFT JOIN legacy_worker_removal_operations r ON r.operation_id=w.prior_removal_operation_id
                    WHERE w.prior_removal_operation_id IS NOT NULL AND
                        (r.state IS DISTINCT FROM 'succeeded' OR (r.workspace_id,r.runtime_id,r.worker_id)
                            IS DISTINCT FROM (w.workspace_id,w.runtime_id,w.worker_id)))
                 OR EXISTS (
                    SELECT 1 FROM legacy_subject_deletion_removals d
                    JOIN legacy_subject_deletion_workers w USING (workspace_id,subject_id,runtime_id,worker_id)
                    JOIN legacy_worker_removal_operations r ON r.operation_id=d.operation_id
                    WHERE w.prior_removal_operation_id IS NOT NULL
                       OR (r.workspace_id,r.runtime_id,r.worker_id,r.input_fingerprint)
                            IS DISTINCT FROM (d.workspace_id,d.runtime_id,d.worker_id,d.input_fingerprint)
                       OR r.state NOT IN ('planned','executing','failed','succeeded')
                       OR (d.completed=1 AND r.state <> 'succeeded')
                       OR (d.request_json::json->>'workspace_id',d.request_json::json->>'source_runtime_id',
                           d.request_json::json->>'worker_id',d.request_json::json->>'operation_id',
                           d.request_json::json->>'input_fingerprint',d.request_json::json->>'archive_id',
                           d.request_json::json->>'removed_at',d.request_json::json->>'policy_id',
                           d.request_json::json->>'session_disposition',d.request_json::json->>'diagnostics_disposition')
                           IS DISTINCT FROM (d.workspace_id,d.runtime_id,d.worker_id,d.operation_id,d.input_fingerprint,
                               r.archive_id,r.created_at,r.policy_id,r.session_disposition,r.diagnostics_disposition)
                       OR (d.completed=1 AND w.is_job=1 AND d.job_purge_receipt_json IS NULL)
                       OR (d.job_purge_receipt_json IS NOT NULL AND
                           (d.job_purge_receipt_json::json->>'workspace_id',d.job_purge_receipt_json::json->>'worker_id',
                            d.job_purge_receipt_json::json->>'operation_id',d.job_purge_receipt_json::json->>'input_fingerprint')
                           IS DISTINCT FROM (d.workspace_id,d.worker_id,d.operation_id,d.input_fingerprint)))
                 OR EXISTS (
                    SELECT 1 FROM legacy_subject_deletion_workers w
                    JOIN legacy_subject_deletions parent USING (workspace_id,subject_id)
                    LEFT JOIN legacy_subject_deletion_removals d USING (workspace_id,subject_id,runtime_id,worker_id)
                    WHERE (parent.completed=1 OR (parent.jobs_erased=1 AND w.is_job=1))
                      AND (
                        (d.operation_id IS NOT NULL AND d.completed<>1)
                        OR (d.operation_id IS NULL AND w.originals_absent=0
                            AND w.prior_removal_operation_id IS NULL
                            AND NOT EXISTS (
                                SELECT 1 FROM legacy_worker_removal_operations r
                                WHERE (r.workspace_id,r.runtime_id,r.worker_id)=(w.workspace_id,w.runtime_id,w.worker_id)
                                  AND r.state='succeeded' AND r.metadata_disposition='tombstone'
                                  AND ((w.is_job=1 AND r.session_disposition='purge' AND r.diagnostics_disposition='purge')
                                    OR (w.is_job=0 AND r.session_disposition='archive' AND r.archive_retention_kind='forever'
                                        AND r.diagnostics_disposition='retain')))
                            AND NOT (w.is_job=0 AND EXISTS (
                                SELECT 1 FROM subject_create_recoveries r
                                WHERE (r.workspace_id,r.runtime_id,r.worker_id)=(w.workspace_id,w.runtime_id,w.worker_id)
                                  AND r.completed=1)))))",
                &[],
            ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
            if inconsistent {
                return Err(Error::Config("PostgreSQL retained Subject deletion contradicts saved Worker removal evidence".into()));
            }

            // Match erase_subject_deleted_jobs: the retained IDs define scope,
            // not proof of erasure. Check both owners of the erased data. Job
            // descendants require the Job via FKs; notification evidence is
            // tied to the source by sequence or via its decision and delivery.
            let job_data_remains: bool = tx.query_one(
                "WITH erased_jobs AS (
                    SELECT j.workspace_id, j.job_id
                    FROM legacy_subject_deletion_jobs j
                    JOIN legacy_subject_deletions d USING (workspace_id,subject_id)
                    WHERE d.jobs_erased=1
                 )
                 SELECT EXISTS (
                    SELECT 1 FROM erased_jobs j JOIN backend_jobs b USING (workspace_id,job_id)
                 ) OR EXISTS (
                    SELECT 1 FROM erased_jobs j JOIN notification_sources s
                      ON s.workspace_id=j.workspace_id AND s.role='backend_job'
                     AND s.facts_json::jsonb #> '{backend_job,job_id}' = to_jsonb(j.job_id)
                 )",
                &[],
            ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
            if job_data_remains {
                return Err(Error::Config("PostgreSQL retained Subject deletion marks Jobs erased but Job data or notifications remain".into()));
            }
            Ok(())
        }).await
    }

    /// Retained removals deny reuse and are read-only evidence, not dispatch
    /// claims. Validate the archived identities against any surviving binding.
    pub(crate) async fn validate_retained_removal_receipts(&self) -> Result<()> {
        self.pool()
            .transact(async |tx| {
                crate::repository_access::postgres::validate_imported_repository_unregistration_receipts(tx).await?;
                let inconsistent: bool = tx.query_one(
                    "SELECT EXISTS (SELECT 1 FROM legacy_runtime_removal_operations r
                     WHERE (r.state='pending' AND NOT EXISTS (SELECT 1 FROM workspace_runtime_bindings b
                         WHERE (b.workspace_id,b.runtime_id,b.binding_id) =
                               (r.workspace_id,r.runtime_id,r.expected_binding_id)))
                       OR (r.binding_removed=1 AND EXISTS (SELECT 1 FROM workspace_runtime_bindings b
                         WHERE (b.workspace_id,b.runtime_id,b.binding_id) =
                               (r.workspace_id,r.runtime_id,r.expected_binding_id)))
                       OR (r.state='cleanup_pending' AND EXISTS (SELECT 1 FROM workspace_runtime_bindings b
                         WHERE (b.workspace_id,b.runtime_id) = (r.workspace_id,r.runtime_id))))",
                    &[],
                ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
                if inconsistent {
                    return Err(Error::Config("PostgreSQL retained Runtime removal contradicts its binding identity".into()));
                }
                Ok(())
            })
            .await
    }

    /// Account admissions with a known dispatch boundary can wait for an
    /// authenticated exact cleanup request after startup. Startup itself sends
    /// no Worker removal. Keep the startup gate for older Worker evidence and
    /// the existing Workdir recovery gate.
    pub(crate) async fn require_no_unsettled_runtime_recovery(
        &self,
        include_workdir: bool,
    ) -> Result<()> {
        let (workdir, unknown_workdir, worker) = self.pool().transact(async |tx| {
            let row = tx.query_one(
                "SELECT EXISTS (SELECT 1 FROM workdir_removal_operations
                                WHERE state='pending' AND operation_origin='postgres'),
                        EXISTS (SELECT 1 FROM workdir_removal_operations
                                WHERE state='pending' AND operation_origin='unknown'),
                        EXISTS (SELECT 1 FROM worker_removal_operations WHERE state = 'executing'
                            AND dispatch_phase = 'legacy_completed_only')
                        OR EXISTS (SELECT 1 FROM legacy_worker_removal_operations r WHERE r.state='executing'
                            AND NOT EXISTS (SELECT 1 FROM legacy_subject_deletion_removals d
                                WHERE d.operation_id=r.operation_id AND d.completed=0
                                  AND (d.workspace_id,d.runtime_id,d.worker_id,d.input_fingerprint)=
                                      (r.workspace_id,r.runtime_id,r.worker_id,r.input_fingerprint)))",
                &[],
            ).await.map_err(unavailable)?;
            Ok((row.try_get::<_, bool>(0).map_err(unavailable)?, row.try_get::<_, bool>(1).map_err(unavailable)?, row.try_get::<_, bool>(2).map_err(unavailable)?))
        }).await.map_err(|_| Error::Config("PostgreSQL Runtime recovery lookup failed".into()))?;
        if unknown_workdir {
            return Err(Error::Config(
                "PostgreSQL cannot recover a pending Workdir removal with unknown origin".into(),
            ));
        }
        if worker || (include_workdir && workdir) {
            return Err(Error::Config(
                "PostgreSQL Runtime recovery is not available for pending removal operations"
                    .into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn resumable_workspace_deletion_operation_ids(&self) -> Result<Vec<String>> {
        self.pool()
            .transact(async |tx| {
                tx.query(
                    "SELECT operation_id FROM workspace_deletion_operations
                 WHERE state IN ('queued', 'running')
                 ORDER BY created_at COLLATE \"C\", operation_id COLLATE \"C\"",
                    &[],
                )
                .await
                .map_err(unavailable)?
                .into_iter()
                .map(|row| row.try_get(0).map_err(unavailable))
                .collect()
            })
            .await
    }
}

pub(super) fn read_workspace(row: Row) -> Result<WorkspaceRecord> {
    Ok(WorkspaceRecord {
        workspace_id: row.try_get(0).map_err(unavailable)?,
        owner_account_id: row.try_get(1).map_err(unavailable)?,
        display_name: row.try_get(2).map_err(unavailable)?,
        state: row.try_get(3).map_err(unavailable)?,
        created_at: row.try_get(4).map_err(unavailable)?,
        updated_at: row.try_get(5).map_err(unavailable)?,
    })
}

pub(super) async fn check_catalog(tx: &impl GenericClient, expected_id: &str) -> Result<()> {
    match catalog_version(tx, expected_id).await? {
        VERSION => Ok(()),
        _ => Err(unsupported_version()),
    }
}

fn unsupported_version() -> Error {
    Error::Config("unsupported PostgreSQL catalog schema version".into())
}

// The caller holds CATALOG_LOCK and commits the schema and version atomically.
async fn migrate_catalog(tx: &Transaction<'_>, expected_id: &str) -> Result<()> {
    let version = catalog_version(tx, expected_id).await?;
    match version {
        31 | 32 | VERSION => (),
        29 | 30 => return Err(Error::Config(format!(
            "unsupported PostgreSQL catalog schema version: PostgreSQL catalog v{version} must be upgraded with a v32 Server",
        ))),
        28 => return Err(Error::Config(
            "unsupported PostgreSQL catalog schema version: PostgreSQL catalog v28 must be upgraded with a v30 Server".into(),
        )),
        27 => return Err(Error::Config(
            "unsupported PostgreSQL catalog schema version: PostgreSQL catalog v27 must be upgraded with a v29 Server".into(),
        )),
        26 => return Err(Error::Config(
            "unsupported PostgreSQL catalog schema version: PostgreSQL catalog v26 must be upgraded with a v28 Server".into(),
        )),
        25 => return Err(Error::Config(
            "unsupported PostgreSQL catalog schema version: PostgreSQL catalog v25 must be upgraded with a v27 Server".into(),
        )),
        24 => return Err(Error::Config(
            "unsupported PostgreSQL catalog schema version: PostgreSQL catalog v24 must be upgraded with a v26 Server".into(),
        )),
        23 => return Err(Error::Config(
            "unsupported PostgreSQL catalog schema version: PostgreSQL catalog v23 must be upgraded with a v25 Server".into(),
        )),
        22 => return Err(Error::Config(
            "unsupported PostgreSQL catalog schema version: PostgreSQL catalog v22 must be upgraded with a v24 Server".into(),
        )),
        // Older releases own their legacy transitions; do not relabel them here.
        16 | 17 => return Err(Error::Config(
            "unsupported PostgreSQL catalog schema version: PostgreSQL catalog v16 or v17 must be upgraded with a v18 Server before starting this version".into(),
        )),
        18 => return Err(Error::Config(
            "unsupported PostgreSQL catalog schema version: PostgreSQL catalog v18 must be upgraded with a v20 Server before starting this version".into(),
        )),
        19 => return Err(Error::Config(
            "unsupported PostgreSQL catalog schema version: PostgreSQL catalog v19 must be upgraded with a v21 Server before starting this version".into(),
        )),
        20 | 21 => return Err(Error::Config(format!(
            "unsupported PostgreSQL catalog schema version: PostgreSQL catalog v{version} must be upgraded with a v22 Server before starting this version"
        ))),
        _ => return Err(unsupported_version()),
    }
    // A version marker alone is not evidence of the adopted schema.
    let shape = tx
        .query_one(
            "SELECT to_regclass('yoi_catalog.legacy_drive_grant_allocator') IS NOT NULL
                AND to_regclass('yoi_catalog.workspace_tag_operations') IS NOT NULL
                AND to_regclass('yoi_catalog.typed_ticket_parent_operations') IS NOT NULL
                AND EXISTS (
                    SELECT 1 FROM pg_constraint
                    WHERE conrelid = to_regclass('yoi_catalog.worker_removal_operations')
                      AND conname = 'worker_removal_dispatch_matches_state'
                )
                AND to_regclass('yoi_catalog.merge_request_source_observations') IS NOT NULL
                AND to_regclass('yoi_catalog.ticket_implementation_results') IS NOT NULL
                AND to_regclass('yoi_catalog.external_workdir_grants') IS NOT NULL
                AND to_regclass('yoi_catalog.audit_events') IS NOT NULL
                AND to_regclass('yoi_catalog.external_workdir_worker_launch_links') IS NOT NULL
                AND to_regclass('yoi_catalog.external_workdir_cleanup_receipts') IS NOT NULL
                AND to_regclass('yoi_catalog.external_workdir_connection_observations') IS NOT NULL
                AND to_regclass('yoi_catalog.backend_jobs') IS NOT NULL
                AND to_regclass('yoi_catalog.backend_job_recording_inputs') IS NOT NULL
                AND to_regclass('yoi_catalog.backend_job_execution_fences') IS NOT NULL,
                (SELECT count(*) FROM pg_attribute
                 WHERE attrelid=to_regclass('yoi_catalog.worker_removal_operations')
                   AND attname IN ('worker_observation_fingerprint','completion_fingerprint')
                   AND NOT attisdropped),
                to_regclass('yoi_catalog.legacy_backend_job_history') IS NOT NULL,
                to_regprocedure('yoi_catalog.is_legacy_backend_job(text,text)') IS NOT NULL,
                to_regclass('yoi_catalog.legacy_backend_job_reference_migration_targets') IS NOT NULL,
                to_regclass('yoi_catalog.legacy_notification_source_preparation_failures') IS NOT NULL,
                to_regclass('yoi_catalog.device_authorizations') IS NOT NULL,
                to_regclass('yoi_catalog.legacy_device_authorization_history') IS NOT NULL,
                to_regclass('yoi_catalog.plugin_uploads') IS NOT NULL,
                to_regclass('yoi_catalog.plugin_operations') IS NOT NULL,
                to_regclass('yoi_catalog.plugin_invocations') IS NOT NULL,
                to_regclass('yoi_catalog.plugin_effect_receipts') IS NOT NULL,
                to_regclass('yoi_catalog.plugin_data_cells') IS NOT NULL,
                to_regclass('yoi_catalog.plugin_data_cursors') IS NOT NULL,
                to_regclass('yoi_catalog.plugin_data_receipts') IS NOT NULL,
                to_regclass('yoi_catalog.plugin_data_purges') IS NOT NULL,
                to_regclass('yoi_catalog.plugin_data_reference_installation') IS NOT NULL,
                EXISTS (SELECT 1 FROM pg_attribute
                    WHERE attrelid=to_regclass('yoi_catalog.audit_events')
                      AND attname='sqlite_imported' AND atttypid='boolean'::regtype
                      AND attnotnull AND atthasdef AND NOT attisdropped)",
            &[],
        )
        .await
        .map_err(unavailable)?;
    let baseline: bool = shape.try_get(0).map_err(unavailable)?;
    let deletion_columns: i64 = shape.try_get(1).map_err(unavailable)?;
    let history: [bool; 4] = [
        shape.try_get(2).map_err(unavailable)?,
        shape.try_get(3).map_err(unavailable)?,
        shape.try_get(4).map_err(unavailable)?,
        shape.try_get(5).map_err(unavailable)?,
    ];
    let device_login: [bool; 2] = [
        shape.try_get(6).map_err(unavailable)?,
        shape.try_get(7).map_err(unavailable)?,
    ];
    let plugin_management: [bool; 2] = [
        shape.try_get(8).map_err(unavailable)?,
        shape.try_get(9).map_err(unavailable)?,
    ];
    let plugin_ledger: [bool; 2] = [
        shape.try_get(10).map_err(unavailable)?,
        shape.try_get(11).map_err(unavailable)?,
    ];
    if !baseline || history != [true; 4] || device_login != [true; 2] || deletion_columns != 0 {
        return Err(unsupported_version());
    }
    let plugin_data: [bool; 5] = [
        shape.try_get(12).map_err(unavailable)?,
        shape.try_get(13).map_err(unavailable)?,
        shape.try_get(14).map_err(unavailable)?,
        shape.try_get(15).map_err(unavailable)?,
        shape.try_get(16).map_err(unavailable)?,
    ];
    let service = service_relations(tx).await?;
    let audit_provenance: bool = shape.try_get(17).map_err(unavailable)?;
    if plugin_management != [true; 2] || plugin_ledger != [true; 2] || plugin_data != [true; 5] {
        return Err(unsupported_version());
    }
    let archives: Vec<bool> = tx
        .query_one(
            "SELECT ARRAY[
            to_regclass('yoi_catalog.typed_ticket_resources') IS NOT NULL,
            to_regclass('yoi_catalog.ticket_objective_link_origins') IS NOT NULL,
            to_regclass('yoi_catalog.artifacts') IS NOT NULL,
            to_regclass('yoi_catalog.workdir_create_legacy_ssh_archives') IS NOT NULL,
            to_regprocedure('yoi_catalog.reject_legacy_asset_history_rewrite()') IS NOT NULL,
            to_regprocedure('yoi_catalog.require_legacy_ssh_archive_receipt()') IS NOT NULL,
            to_regprocedure('yoi_catalog.reject_archived_workdir_create_write()') IS NOT NULL,
            EXISTS (SELECT 1 FROM pg_trigger
                    WHERE tgrelid = to_regclass('yoi_catalog.workdir_create_operations')
                      AND tgname = 'workdir_ssh_archive_blocks_transition' AND tgenabled = 'O'),
            EXISTS (SELECT 1 FROM pg_trigger
                    WHERE tgrelid = to_regclass('yoi_catalog.workdir_create_credential_candidates')
                      AND tgname = 'workdir_ssh_archive_blocks_candidates' AND tgenabled = 'O'),
            EXISTS (SELECT 1 FROM pg_trigger
                    WHERE tgrelid = to_regclass('yoi_catalog.workdir_create_legacy_ssh_archives')
                      AND tgname = 'workdir_ssh_archive_requires_receipt' AND tgenabled = 'O')
        ]",
            &[],
        )
        .await
        .map_err(unavailable)?
        .try_get(0)
        .map_err(unavailable)?;
    if !service.iter().all(|present| *present)
        || !audit_provenance
        || !archives.iter().all(|present| *present)
    {
        return Err(unsupported_version());
    }
    if !subject_deletion_archive_shape(tx)
        .await?
        .iter()
        .all(|present| *present)
    {
        return Err(unsupported_version());
    }
    if passkey_ceremony_shape(tx).await? != [true; 5] {
        return Err(unsupported_version());
    }
    let fences = legacy_operation_fence_shape(tx).await?;
    let launch_config_grants: Vec<bool> = tx
        .query_one(
            "SELECT ARRAY[
                to_regclass('yoi_catalog.worker_launch_policies') IS NOT NULL,
                to_regclass('yoi_catalog.worker_launch_policy_history') IS NOT NULL,
                to_regclass('yoi_catalog.worker_launch_policy_operations') IS NOT NULL,
                to_regclass('yoi_catalog.workspace_config_grants') IS NOT NULL,
                to_regclass('yoi_catalog.workspace_config_grants_active_worker') IS NOT NULL,
                EXISTS (SELECT 1 FROM pg_constraint
                    WHERE conrelid=to_regclass('yoi_catalog.workdir_registry')
                      AND conname='workdir_registry_workspace_config_grant' AND convalidated)
            ]",
            &[],
        )
        .await
        .map_err(unavailable)?
        .try_get(0)
        .map_err(unavailable)?;
    let fences_present = fences.iter().all(|present| *present);
    let grants_present = launch_config_grants.iter().all(|present| *present);
    let diagnostics: Vec<bool> = tx
        .query_one(
            "SELECT ARRAY[
                to_regclass('yoi_catalog.worker_orphan_diagnostics') IS NOT NULL,
                to_regclass('yoi_catalog.worker_registry_projection_diagnostics') IS NOT NULL,
                to_regclass('yoi_catalog.legacy_projection_diagnostic_allocator') IS NOT NULL,
                to_regclass('yoi_catalog.workspace_runtime_verification_archive') IS NOT NULL,
                to_regclass('yoi_catalog.workspace_runtime_binding_verification_archive') IS NOT NULL
            ]",
            &[],
        )
        .await
        .map_err(unavailable)?
        .try_get(0)
        .map_err(unavailable)?;
    if !fences_present {
        return Err(unsupported_version());
    }
    let diagnostics_present = diagnostics.iter().all(|present| *present);
    let raw_metadata = ticket_raw_metadata_shape(tx).await?;
    let removal_receipts = removal_receipt_archive_shape(tx).await?;
    let lifecycle = lifecycle_notification_shape(tx).await?;
    let workdir_origin = workdir_removal_origin_shape(tx).await?;
    if !grants_present
        || !diagnostics_present
        || raw_metadata != Some(true)
        || !removal_receipts.iter().all(|present| *present)
    {
        return Err(unsupported_version());
    }
    match (version, lifecycle, workdir_origin) {
        (VERSION, [true, true, true, true], [true, true, true, true]) => return Ok(()),
        (32, [true, true, true, true], [false, false, false, false]) => (),
        (31, [false, false, false, false], [false, false, false, false]) => install_v32(tx).await?,
        _ => return Err(unsupported_version()),
    }
    install_v33(tx).await?;
    tx.execute(
        "UPDATE yoi_catalog.catalog_identity SET schema_version = $1 WHERE singleton",
        &[&VERSION],
    )
    .await
    .map_err(unavailable)?;
    Ok(())
}

async fn lifecycle_notification_shape(tx: &Transaction<'_>) -> Result<[bool; 4]> {
    let row = tx
        .query_one(
            "SELECT to_regclass('yoi_catalog.notification_worker_lifecycle_identity') IS NOT NULL,
                to_regclass('yoi_catalog.worker_lifecycle_scan_offers') IS NOT NULL,
                to_regclass('yoi_catalog.worker_lifecycle_notification_requests') IS NOT NULL,
                to_regclass('yoi_catalog.worker_lifecycle_notification_acknowledgements') IS NOT NULL",
            &[],
        )
        .await
        .map_err(unavailable)?;
    Ok([row.get(0), row.get(1), row.get(2), row.get(3)])
}

async fn install_v32(tx: &Transaction<'_>) -> Result<()> {
    tx.batch_execute(WORKER_LIFECYCLE_NOTIFICATION_SCHEMA)
        .await
        .map_err(unavailable)
}

async fn workdir_removal_origin_shape(tx: &Transaction<'_>) -> Result<[bool; 4]> {
    let row = tx.query_one(
        "SELECT EXISTS (SELECT 1 FROM pg_attribute
                        WHERE attrelid=to_regclass('yoi_catalog.workdir_removal_operations')
                          AND attname='operation_origin' AND NOT attisdropped),
                EXISTS (SELECT 1 FROM pg_attribute a JOIN pg_attrdef d
                          ON (d.adrelid,d.adnum)=(a.attrelid,a.attnum)
                        WHERE a.attrelid=to_regclass('yoi_catalog.workdir_removal_operations')
                          AND a.attname='operation_origin' AND NOT a.attisdropped AND a.attnotnull
                          AND a.atttypid='text'::regtype
                          AND pg_get_expr(d.adbin,d.adrelid)='''unknown''::text'),
                EXISTS (SELECT 1 FROM pg_constraint
                        WHERE conrelid=to_regclass('yoi_catalog.workdir_removal_operations')
                          AND conname='workdir_removal_operation_origin' AND convalidated),
                EXISTS (SELECT 1 FROM pg_trigger
                        WHERE tgrelid=to_regclass('yoi_catalog.workdir_removal_operations')
                          AND tgname='workdir_removal_origin_guard' AND tgenabled='O'
                          AND tgfoid=to_regprocedure('yoi_catalog.guard_workdir_removal_origin()'))",
        &[],
    ).await.map_err(unavailable)?;
    Ok([row.get(0), row.get(1), row.get(2), row.get(3)])
}

async fn install_v33(tx: &Transaction<'_>) -> Result<()> {
    tx.batch_execute(include_str!("postgres_catalog_v33.sql"))
        .await
        .map_err(unavailable)
}

async fn ticket_raw_metadata_shape(tx: &Transaction<'_>) -> Result<Option<bool>> {
    tx.query_opt(
        "SELECT attnotnull AND atthasdef AND atttypid = 'text'::regtype
                    AND EXISTS (SELECT 1 FROM pg_constraint
                                WHERE conrelid=attrelid AND contype='c' AND convalidated
                                  AND conname='typed_ticket_meta_raw_object')
             FROM pg_attribute WHERE attrelid='yoi_catalog.typed_tickets'::regclass
               AND attname='meta_raw_json' AND NOT attisdropped",
        &[],
    )
    .await
    .map_err(unavailable)?
    .map(|row| row.try_get(0).map_err(unavailable))
    .transpose()
}

async fn removal_receipt_archive_shape(tx: &Transaction<'_>) -> Result<Vec<bool>> {
    tx.query_one(
        "SELECT ARRAY[
            to_regclass('yoi_catalog.legacy_repository_unregistration_receipts') IS NOT NULL,
            to_regclass('yoi_catalog.legacy_runtime_removal_operations') IS NOT NULL,
            to_regclass('yoi_catalog.legacy_runtime_removal_one_active_runtime') IS NOT NULL,
            to_regprocedure('yoi_catalog.reject_legacy_removal_receipt_update()') IS NOT NULL,
            EXISTS (SELECT 1 FROM pg_trigger
                WHERE tgrelid=to_regclass('yoi_catalog.legacy_repository_unregistration_receipts')
                  AND tgname='legacy_repository_unregistration_receipt_immutable' AND tgenabled='O'),
            EXISTS (SELECT 1 FROM pg_trigger
                WHERE tgrelid=to_regclass('yoi_catalog.legacy_runtime_removal_operations')
                  AND tgname='legacy_runtime_removal_operation_immutable' AND tgenabled='O')
        ]",
        &[],
    )
    .await
    .map_err(unavailable)?
    .try_get(0)
    .map_err(unavailable)
}

async fn install_v31(tx: &Transaction<'_>) -> Result<()> {
    tx.batch_execute(DIAGNOSTIC_ARCHIVE_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(TICKET_RAW_METADATA_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(REMOVAL_RECEIPT_ARCHIVE_SCHEMA)
        .await
        .map_err(unavailable)
}

async fn legacy_operation_fence_shape(tx: &Transaction<'_>) -> Result<Vec<bool>> {
    tx.query_one(
        "SELECT ARRAY[
            to_regclass('yoi_catalog.workdir_create_credential_retentions') IS NOT NULL,
            to_regclass('yoi_catalog.legacy_worker_restore_intents') IS NOT NULL,
            to_regclass('yoi_catalog.legacy_worker_restore_intent_pending_domain') IS NOT NULL,
            to_regprocedure('yoi_catalog.reject_imported_ssh_create_transition()') IS NOT NULL,
            to_regprocedure('yoi_catalog.reject_imported_ssh_retention_change()') IS NOT NULL,
            to_regprocedure('yoi_catalog.reject_imported_ssh_secret_change()') IS NOT NULL,
            EXISTS (SELECT 1 FROM pg_trigger
                    WHERE tgrelid=to_regclass('yoi_catalog.server_secret_objects')
                      AND tgname='imported_ssh_secret_change_fence' AND tgenabled='O'),
            EXISTS (SELECT 1 FROM pg_trigger
                    WHERE tgrelid=to_regclass('yoi_catalog.workdir_create_operations')
                      AND tgname='imported_ssh_create_transition_fence' AND tgenabled='O'),
            EXISTS (SELECT 1 FROM pg_trigger
                    WHERE tgrelid=to_regclass('yoi_catalog.workdir_create_credential_retentions')
                      AND tgname='imported_ssh_retention_change_fence' AND tgenabled='O'),
            EXISTS (SELECT 1 FROM pg_constraint
                    WHERE conrelid=to_regclass('yoi_catalog.workdir_create_credential_retentions')
                      AND conname='retained_ssh_candidate' AND contype='f'
                      AND confdeltype='r' AND convalidated),
            EXISTS (SELECT 1 FROM pg_constraint
                    WHERE conrelid=to_regclass('yoi_catalog.workdir_create_credential_retentions')
                      AND conname='retained_ssh_key_version' AND contype='f'
                      AND confdeltype='r' AND convalidated),
            EXISTS (SELECT 1 FROM pg_constraint
                    WHERE conrelid=to_regclass('yoi_catalog.workdir_create_credential_retentions')
                      AND conname='retained_ssh_private_key' AND contype='f'
                      AND confdeltype='r' AND convalidated)
        ]",
        &[],
    )
    .await
    .map_err(unavailable)?
    .try_get(0)
    .map_err(unavailable)
}

async fn passkey_ceremony_shape(tx: &Transaction<'_>) -> Result<[bool; 5]> {
    let row = tx
        .query_one(
            "SELECT to_regclass('yoi_catalog.auth_challenges') IS NOT NULL,
                to_regclass('yoi_catalog.passkey_addition_codes') IS NOT NULL,
                to_regclass('yoi_catalog.passkey_addition_receipts') IS NOT NULL,
                to_regclass('yoi_catalog.passkey_credential_owner_unique') IS NOT NULL,
                EXISTS (SELECT 1 FROM pg_constraint
                        WHERE conrelid=to_regclass('yoi_catalog.passkey_addition_receipts')
                          AND conname='passkey_receipt_credential_owner'
                          AND contype='f' AND convalidated)",
            &[],
        )
        .await
        .map_err(unavailable)?;
    Ok([
        row.try_get(0).map_err(unavailable)?,
        row.try_get(1).map_err(unavailable)?,
        row.try_get(2).map_err(unavailable)?,
        row.try_get(3).map_err(unavailable)?,
        row.try_get(4).map_err(unavailable)?,
    ])
}

async fn install_service_v24(tx: &Transaction<'_>) -> Result<()> {
    tx.batch_execute(PLUGIN_SERVICE_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(PLUGIN_SERVICE_DELIVERY_SCHEMA)
        .await
        .map_err(unavailable)
}

async fn subject_deletion_archive_shape(tx: &Transaction<'_>) -> Result<Vec<bool>> {
    tx.query_one(
        "SELECT ARRAY[
            to_regclass('yoi_catalog.legacy_subject_deletions') IS NOT NULL,
            to_regclass('yoi_catalog.legacy_subject_deletion_workers') IS NOT NULL,
            to_regclass('yoi_catalog.legacy_subject_deletion_removals') IS NOT NULL,
            to_regclass('yoi_catalog.legacy_subject_deletion_jobs') IS NOT NULL,
            to_regclass('yoi_catalog.legacy_subject_deletion_allocations') IS NOT NULL,
            to_regprocedure('yoi_catalog.reject_legacy_subject_deletion_update()') IS NOT NULL
        ] || ARRAY(
            SELECT EXISTS (SELECT 1 FROM pg_trigger
                WHERE tgrelid=to_regclass('yoi_catalog.' || name)
                  AND tgname=name || '_immutable' AND tgenabled='O')
            FROM unnest(ARRAY['legacy_subject_deletions', 'legacy_subject_deletion_workers',
                'legacy_subject_deletion_removals', 'legacy_subject_deletion_jobs',
                'legacy_subject_deletion_allocations']) AS tables(name))",
        &[],
    )
    .await
    .map_err(unavailable)?
    .try_get(0)
    .map_err(unavailable)
}

async fn service_relations(tx: &Transaction<'_>) -> Result<Vec<bool>> {
    tx.query_one(
        "SELECT ARRAY[
            to_regclass('yoi_catalog.plugin_service_consumers') IS NOT NULL,
            to_regclass('yoi_catalog.plugin_service_retention') IS NOT NULL,
            to_regclass('yoi_catalog.plugin_service_released_proofs') IS NOT NULL,
            to_regclass('yoi_catalog.plugin_service_released_proofs_release_sequence_seq') IS NOT NULL,
            to_regclass('yoi_catalog.plugin_service_recovery_audit') IS NOT NULL,
            to_regclass('yoi_catalog.plugin_service_delivery_attempts') IS NOT NULL
        ]",
        &[],
    ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)
}

#[cfg(test)]
pub(in crate::worker_source::runtime_request) const V18_FIXTURE_STORES: [&str; 3] = [
    LOCAL_SHARED_STORES,
    BACKEND_JOB_SCHEMA,
    JOB_SETTLEMENT_SCHEMA,
];

async fn install_v18(tx: &Transaction<'_>) -> Result<()> {
    tx.batch_execute(LOCAL_SHARED_STORES)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(BACKEND_JOB_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(JOB_SETTLEMENT_SCHEMA)
        .await
        .map_err(unavailable)?;
    Ok(())
}

async fn catalog_version(tx: &impl GenericClient, expected_id: &str) -> Result<i32> {
    let marker_exists: bool = tx
        .query_one(
            "SELECT to_regclass('yoi_catalog.catalog_identity') IS NOT NULL",
            &[],
        )
        .await
        .map_err(unavailable)?
        .try_get(0)
        .map_err(unavailable)?;
    if !marker_exists {
        return Err(Error::Config(
            "PostgreSQL catalog is not initialized".into(),
        ));
    }
    let row = tx
        .query_opt(
            "SELECT catalog_id, schema_version FROM yoi_catalog.catalog_identity WHERE singleton",
            &[],
        )
        .await
        .map_err(unavailable)?;
    let Some(row) = row else {
        return Err(Error::Config(
            "PostgreSQL catalog identity is missing".into(),
        ));
    };
    if row.try_get::<_, &str>(0).map_err(unavailable)? != expected_id {
        return Err(Error::Config("PostgreSQL catalog identity mismatch".into()));
    }
    row.try_get(1).map_err(unavailable)
}

async fn initialize_catalog(tx: &Transaction<'_>, catalog_id: &str) -> Result<()> {
    // Refuse public objects and other schemas, extensions and DDL hooks.
    // Provisioning must exclude non-cooperating DDL writers; this is not an
    // adoption check for arbitrary databases or a repair path for old ones.
    let eligible: bool = tx.query_one(
        "SELECT EXISTS (
             SELECT 1 FROM pg_database WHERE datname = current_database()
               AND NOT datistemplate AND pg_get_userbyid(datdba) = current_user
         ) AND NOT EXISTS (
             SELECT 1 FROM pg_namespace WHERE nspname NOT IN ('pg_catalog', 'pg_toast', 'information_schema', 'public')
         ) AND NOT EXISTS (
             SELECT 1 FROM pg_depend d JOIN pg_namespace n ON n.oid = d.refobjid
             WHERE d.refclassid = 'pg_namespace'::regclass AND n.nspname = 'public'
         ) AND NOT EXISTS (SELECT 1 FROM pg_extension WHERE extname <> 'plpgsql')
           AND NOT EXISTS (SELECT 1 FROM pg_event_trigger)
           AND NOT EXISTS (SELECT 1 FROM pg_publication)
           AND NOT EXISTS (SELECT 1 FROM pg_foreign_server)",
        &[],
    ).await.map_err(unavailable)?.try_get(0).map_err(unavailable)?;
    if !eligible {
        return Err(Error::Config(
            "PostgreSQL catalog initialization requires an owned, empty dedicated database".into(),
        ));
    }

    tx.batch_execute("CREATE SCHEMA yoi_catalog")
        .await
        .map_err(unavailable)?;
    tx.batch_execute(AUTHORITY_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(PROOF_SCHEMA).await.map_err(unavailable)?;
    tx.batch_execute(STARTUP_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(WORKSPACE_BOOTSTRAP_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(TICKET_CREATION_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(TICKET_UPDATES_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(WORKER_RETENTION_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(WORKER_AUTHORITY_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(LEGACY_WORKER_EVIDENCE_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(OPTIONAL_LAUNCH_BINDING_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(WORKDIR_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(LEGACY_WORKER_RETIREMENT_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(DRIVE_AND_SUBJECT_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(DRIVE_AUDIT_WATERMARK_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(TICKET_CLASSIFICATION_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(ACCOUNT_REMOVAL_DISPATCH_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(MERGE_REQUEST_SCHEMA_V15)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(IMPLEMENTATION_RESULT_SCHEMA_V16)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(EXTERNAL_WORKDIR_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(EXTERNAL_WORKDIR_AUDIT)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(AUDIT_PROVENANCE_SCHEMA)
        .await
        .map_err(unavailable)?;
    install_v18(tx).await?;
    tx.batch_execute(SQLITE_HISTORY_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(DEVICE_LOGIN_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(REMOVE_WORKER_DELETION_FINGERPRINTS)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(PLUGIN_CATALOG_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(PLUGIN_LEDGER_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(PLUGIN_DATA_SCHEMA)
        .await
        .map_err(unavailable)?;
    install_service_v24(tx).await?;
    tx.batch_execute(LEGACY_ASSET_ARCHIVE_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(SUBJECT_DELETION_ARCHIVE_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(PASSKEY_CEREMONY_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(LEGACY_OPERATION_FENCES_SCHEMA)
        .await
        .map_err(unavailable)?;
    tx.batch_execute(LAUNCH_CONFIG_GRANTS_SCHEMA)
        .await
        .map_err(unavailable)?;
    install_v31(tx).await?;
    install_v32(tx).await?;
    install_v33(tx).await?;
    tx.execute(
        "INSERT INTO yoi_catalog.catalog_identity (singleton, catalog_id, schema_version) VALUES (TRUE, $1, $2)",
        &[&catalog_id, &VERSION],
    ).await.map_err(unavailable)?;
    Ok(())
}
