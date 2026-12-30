#![doc = include_str!("../README.md")]

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use rusqlite::backup::Backup;
use rusqlite::{Connection, ErrorCode, OpenFlags, Transaction, TransactionBehavior, params};
use uuid::Uuid;

mod legacy_owner;
mod owner;
pub use owner::DatabaseIdentity;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const MIGRATION_TABLE: &str = "__yoi_feature_schema_migrations";
const SNAPSHOT_FORMAT: &str = "yoi-feature-storage-v1";
const SNAPSHOT_MANIFEST: &str = "manifest.txt";
const MAX_IDENTIFIER_BYTES: usize = 128;
const HOST_CATALOG_SCOPE: &str = "_host_catalog";
/// Scope-admission record for a retired SQLite Host catalog. The new owner
/// stores and validates the transfer's own versioned contents after this line.
pub const HOST_CATALOG_TRANSFER_HEADER: &str = "v2 host-catalog-transfer\n";

pub type Result<T> = std::result::Result<T, FeatureStorageError>;
pub type FeatureHistoryValidation =
    for<'connection> fn(&Transaction<'connection>, &[(u32, String)]) -> Result<()>;
pub type FeatureMigrationApply = for<'connection> fn(&Transaction<'connection>) -> Result<()>;

#[derive(Debug, thiserror::Error)]
pub enum FeatureStorageError {
    #[error("Feature storage identity conflict: {0}")]
    Identity(String),
    #[error(
        "Feature storage outcome unknown for {identity:?}: {detail}; reconcile the same request, do not recreate it"
    )]
    OutcomeUnknown {
        identity: DatabaseIdentity,
        detail: String,
    },
    #[error("invalid {kind} storage identifier `{value}`")]
    InvalidIdentifier { kind: &'static str, value: String },
    #[error("Feature `{0}` is not registered with this Host storage manager")]
    FeatureNotRegistered(String),
    #[error("Feature `{0}` is already registered with this Host storage manager")]
    FeatureAlreadyRegistered(String),
    #[error("invalid migration plan for Feature `{feature}`: {detail}")]
    InvalidMigrationPlan { feature: String, detail: String },
    #[error("Feature registration belongs to a different Host storage manager")]
    ForeignRegistration,
    #[error("Feature storage is shutting down")]
    ShuttingDown,
    #[error("Feature storage for scope `{0}` is undergoing maintenance")]
    ScopeMaintenance(String),
    #[error("Feature database is closed")]
    DatabaseClosed,
    #[error(
        "Feature `{feature}` database schema version {actual} is newer than supported version {supported}"
    )]
    UnsupportedSchema {
        feature: String,
        actual: u32,
        supported: u32,
    },
    #[error("Feature `{feature}` migration history is incompatible: {detail}")]
    MigrationHistory { feature: String, detail: String },
    #[error("Feature `{feature}` migration {version} (`{name}`) failed: {detail}")]
    MigrationFailed {
        feature: String,
        version: u32,
        name: String,
        detail: String,
    },
    #[error("Feature storage snapshot is invalid: {0}")]
    InvalidSnapshot(String),
    #[error("Feature storage destination already exists: {0}")]
    DestinationExists(String),
    #[error("Feature storage operation failed: {0}")]
    Operation(String),
    #[error("feature storage I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("feature storage SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

impl FeatureStorageError {
    /// Lets a Feature reject a domain operation while retaining transaction rollback.
    pub fn operation(message: impl Into<String>) -> Self {
        Self::Operation(message.into())
    }
}

/// Feature-owned schema changes. Commits pending changes and history in one IMMEDIATE transaction.
/// Failure rolls back both changes and history, allowing retry on the next open.
/// By default, rejects stored versions/names that differ from the plan and newer schemas.
/// See [`FeatureRegistration::with_history_validation`] for published history compatibility.
#[derive(Clone, Copy)]
pub struct FeatureMigration {
    version: u32,
    name: &'static str,
    apply: FeatureMigrationApply,
}

impl FeatureMigration {
    pub const fn new(version: u32, name: &'static str, apply: FeatureMigrationApply) -> Self {
        Self {
            version,
            name,
            apply,
        }
    }

    /// Executes this registered migration, also useful for immutable schema references.
    pub fn apply(&self, transaction: &Transaction<'_>) -> Result<()> {
        (self.apply)(transaction)
    }

    pub fn version(&self) -> u32 {
        self.version
    }

    pub fn name(&self) -> &'static str {
        self.name
    }
}

#[derive(Clone, Copy)]
pub struct FeatureRegistration {
    feature_id: &'static str,
    migrations: &'static [FeatureMigration],
    history_validation: Option<FeatureHistoryValidation>,
    baseline: Option<FeatureMigration>,
}

impl FeatureRegistration {
    pub const fn new(feature_id: &'static str, migrations: &'static [FeatureMigration]) -> Self {
        Self {
            feature_id,
            migrations,
            history_validation: None,
            baseline: None,
        }
    }

    /// Installs this Feature's finite published receipt/shape compatibility check.
    /// The check runs before migrations in the same transaction and receives saved
    /// receipts ordered by version. It replaces the default prefix/newer-schema check
    /// and must reject unknown histories and unsupported schema shapes, even for saved
    /// versions above the plan. It grants neither adoption nor domain authority.
    /// Saved names at registered versions must still match the plan.
    ///
    /// With this check, registered versions may have gaps but must be nonzero and
    /// strictly increasing (otherwise they must be contiguous from 1). After success,
    /// only registered versions above the highest saved version are applied, or all
    /// on an empty history. Missing historical versions are not backfilled; accepted
    /// extension receipts are retained, never rewritten. The check must also accept
    /// the resulting history on subsequent opens.
    pub const fn with_history_validation(mut self, validate: FeatureHistoryValidation) -> Self {
        self.history_validation = Some(validate);
        self
    }

    /// Initializes an empty database directly, atomically with a single baseline receipt.
    /// The baseline identity must occur in the plan; existing histories are never rewritten.
    /// Custom history validation must accept the single baseline receipt and its schema.
    /// Without a custom validator, both the original prefix and baseline-started prefix
    /// are accepted. Registered migrations above the baseline still run on first creation.
    pub const fn with_baseline(
        mut self,
        version: u32,
        name: &'static str,
        initialize: FeatureMigrationApply,
    ) -> Self {
        self.baseline = Some(FeatureMigration::new(version, name, initialize));
        self
    }

    pub fn feature_id(&self) -> &'static str {
        self.feature_id
    }
}

#[cfg(feature = "test-support")]
mod lifecycle_observation;
#[cfg(feature = "test-support")]
pub use lifecycle_observation::LifecycleObservation;

#[cfg(feature = "test-support")]
#[path = "open_observation.rs"]
mod open_observation;
#[cfg(feature = "test-support")]
pub use open_observation::OpenObservation;

#[derive(Clone, Debug)]
pub struct RegisteredFeature {
    manager_id: Uuid,
    feature_id: String,
    #[cfg(feature = "test-support")]
    observation: Arc<open_observation::Counters>,
}

impl RegisteredFeature {
    /// Instance-local physical-operation counters for fixture assertions. The
    /// observer retains no database and cannot replace or suppress durable I/O.
    #[cfg(feature = "test-support")]
    pub fn open_observation(&self) -> OpenObservation {
        self.observation.snapshot()
    }

    pub fn feature_id(&self) -> &str {
        &self.feature_id
    }
}

/// Manages physical layout, connections, migrations, and shutdown within a trusted Host.
///
/// Features own schemas and domain transactions; the Host owns authentication before calls.
/// This separation is an in-process API boundary, not a sandbox for arbitrary native code.
/// The owner checks physical identity and holds advisory process-wide lifecycle leases.
/// The constructing Host still protects the root against native code bypassing this owner.
/// Registration alone creates no database and does not delete existing data for disabled Features.
#[derive(Clone)]
pub struct FeatureStorage {
    inner: Arc<FeatureStorageInner>,
}

struct FeatureStorageInner {
    id: Uuid,
    root: PathBuf,
    state: Mutex<FeatureStorageState>,
    lifecycle_established: Arc<owner::EstablishedLocks>,
    #[cfg(feature = "test-support")]
    lifecycle_observation: Arc<lifecycle_observation::Counters>,
}

struct FeatureStorageState {
    running: bool,
    registrations: HashMap<String, FeatureRegistration>,
    connections: HashMap<(String, String), Weak<FeatureDatabaseInner>>,
    maintenance: HashSet<String>,
    deletion_fences: HashSet<String>,
}

#[derive(Clone, Copy)]
enum Admission<'a> {
    Provision {
        request: &'a str,
        evidence: &'a str,
    },
    Adopt {
        request: &'a str,
        evidence: &'a str,
        validate: &'a dyn Fn(&Transaction<'_>) -> Result<()>,
    },
}

impl Admission<'_> {
    fn request(&self) -> &str {
        match self {
            Self::Provision { request, .. } | Self::Adopt { request, .. } => request,
        }
    }
    fn evidence(&self) -> &str {
        match self {
            Self::Provision { evidence, .. } | Self::Adopt { evidence, .. } => evidence,
        }
    }
    fn kind(&self) -> &'static str {
        match self {
            Self::Provision { .. } => "provision",
            Self::Adopt { .. } => "adopt",
        }
    }
}

impl FeatureStorage {
    /// Lazy manager. Creates no directories or databases until a registered
    /// Feature is opened, restored, or backed up.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            inner: Arc::new(FeatureStorageInner {
                id: Uuid::now_v7(),
                root: root.into(),
                state: Mutex::new(FeatureStorageState {
                    running: true,
                    registrations: HashMap::new(),
                    connections: HashMap::new(),
                    maintenance: HashSet::new(),
                    deletion_fences: HashSet::new(),
                }),
                lifecycle_established: Arc::default(),
                #[cfg(feature = "test-support")]
                lifecycle_observation: Arc::default(),
            }),
        }
    }

    /// Read-only cumulative lifecycle diagnostics shared by this manager's Host
    /// and Feature handles, independent of per-registration open observations.
    #[cfg(feature = "test-support")]
    pub fn lifecycle_observation(&self) -> LifecycleObservation {
        self.inner.lifecycle_observation.snapshot()
    }

    pub fn for_server_database(database_path: impl AsRef<Path>) -> Result<Self> {
        let database_path = database_path.as_ref();
        let parent = database_path.parent().ok_or_else(|| {
            FeatureStorageError::Operation(format!(
                "Server database path `{}` has no parent",
                database_path.display()
            ))
        })?;
        Ok(Self::new(parent.join("feature-storage")))
    }

    /// Admits the Host control-plane database under the same physical identity
    /// and lifecycle contract as Feature DBs. The Host's explicit configuration
    /// selects this path; the domain prepare function must validate existing
    /// receipts/shapes before modifying a nonempty database. It may own several
    /// schema transactions; admission is complete only after physical identity
    /// commits and the owner receipt is reconciled.
    pub fn open_host_catalog<E>(
        &self,
        path: &Path,
        request: &str,
        authority_evidence: &str,
        prepare: impl FnOnce(&mut Connection) -> std::result::Result<(), E>,
    ) -> std::result::Result<FeatureDatabase, E>
    where
        E: From<FeatureStorageError>,
    {
        let scope = HOST_CATALOG_SCOPE;
        let feature = "catalog";
        let operation = || -> Result<_> {
            check_admission(request, authority_evidence)?;
            // Outside the public scope identifier grammar: a Workspace cannot
            // collide with, delete or restore the Host catalog lifecycle.
            let lifecycle = self.lifecycle(scope);
            let lease = lifecycle.lock(true)?;
            let known = lifecycle.lookup(scope, feature)?;
            let established = known.is_some();
            let binding = if let Some(binding) = known {
                binding.check_file(path)?;
                lifecycle.reserve(
                    scope,
                    feature,
                    owner::ReservationPath::new(path),
                    request,
                    lifecycle.request_kind(request)?.as_deref().ok_or_else(|| {
                        FeatureStorageError::Identity("catalog request differs".into())
                    })?,
                    authority_evidence,
                )?
            } else {
                lifecycle.reserve(
                    scope,
                    feature,
                    owner::ReservationPath::new(path),
                    request,
                    lifecycle
                        .request_kind(request)?
                        .as_deref()
                        .unwrap_or(if path.exists() { "adopt" } else { "provision" }),
                    authority_evidence,
                )?
            };
            let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            configure_connection(&connection)?;
            Ok((lifecycle, lease, binding, connection, established))
        };
        let (lifecycle, _lease, binding, mut connection, established) =
            operation().map_err(E::from)?;
        // Never silently repair a corrupt stored identity on an established DB.
        let identity_exists: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='__yoi_storage_identity')",
                [],
                |r| r.get(0),
            )
            .map_err(FeatureStorageError::from)
            .map_err(E::from)?;
        if established && !identity_exists {
            return Err(E::from(FeatureStorageError::Identity(
                "stored DB identity is missing".into(),
            )));
        }
        if identity_exists {
            binding.check_database(&connection).map_err(E::from)?;
        }
        prepare(&mut connection)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(FeatureStorageError::from)
            .map_err(E::from)?;
        binding.persist(&tx).map_err(E::from)?;
        tx.commit()
            .map_err(FeatureStorageError::from)
            .map_err(E::from)?;
        lifecycle
            .complete(&binding)
            .map_err(|error| E::from(binding.unknown(error)))?;
        Ok(FeatureDatabase {
            inner: Arc::new(FeatureDatabaseInner {
                scope_id: scope.into(),
                feature_id: feature.into(),
                accepting_operations: Arc::new(AtomicBool::new(true)),
                query_only: false,
                connection: Mutex::new(Some(connection)),
                root: self.inner.root.clone(),
                lifecycle_established: self.inner.lifecycle_established.clone(),
                #[cfg(feature = "test-support")]
                lifecycle_observation: self.inner.lifecycle_observation.clone(),
                path: path.into(),
                binding,
            }),
        })
    }

    /// Check an offline backup against this Host's currently owned catalog.
    /// The original file is checked by physical identity, the backup by the
    /// identity stored in its pages. This does not adopt either file, and
    /// does not attest the backup's freshness or compare its domain rows.
    pub fn verify_host_catalog_snapshot(&self, original: &Path, snapshot: &Path) -> Result<()> {
        for path in [original, snapshot, &self.inner.root.join(".owner.sqlite")] {
            if !fs::symlink_metadata(path)?.is_file() {
                return Err(FeatureStorageError::Identity(
                    "expected regular Host catalog, backup and ownership files".into(),
                ));
            }
        }
        let scope = HOST_CATALOG_SCOPE;
        let feature = "catalog";
        let lifecycle = self.lifecycle(scope);
        let _lease = lifecycle.lock(false)?;
        let binding = lifecycle.lookup(scope, feature)?.ok_or_else(|| {
            FeatureStorageError::Identity("no current Host catalog ownership record".into())
        })?;
        binding.check_file(original)?;
        let original = Connection::open_with_flags(original, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        binding.check_database(&original)?;
        let snapshot = Connection::open_with_flags(snapshot, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        binding.check_database(&snapshot)
    }

    /// Path in the existing scope admission ledger for the Host's authority
    /// transfer, distinct from either database and all their sidecars.
    pub fn host_catalog_transfer_path(&self) -> PathBuf {
        self.inner
            .root
            .join(".scope-locks")
            .join(format!("{HOST_CATALOG_SCOPE}.lock"))
    }

    /// Excludes managed legacy catalog admission and effects while the caller
    /// checks the offline source and records its authority transfer. This does
    /// not open a database or prove that uncooperative writers were stopped.
    pub fn try_lock_host_catalog_transfer(&self) -> Result<fs::File> {
        self.lifecycle(HOST_CATALOG_SCOPE).try_lock_exclusive()
    }

    /// Shares the Host lease with legacy offline inspection when an owner exists.
    pub fn guard_legacy_catalog_inspection(&self) -> Result<Option<fs::File>> {
        if !self.inner.root.try_exists()? {
            return Ok(None);
        }
        let lease = self.lifecycle(HOST_CATALOG_SCOPE).lock(false)?;
        require_legacy_catalog(&self.inner.root, HOST_CATALOG_SCOPE)?;
        Ok(Some(lease))
    }

    /// Checks a stopped Host's private snapshots against the physical identity of
    /// the captured catalog file. The caller supplies consistent, read-only
    /// snapshots of this owner's ledger and catalog, fences all old writers and
    /// rechecks their provenance before publishing. No SQLite opens on the
    /// original paths and no lock/owner initialization are performed here.
    pub fn verify_captured_host_catalog(
        &self,
        owner_snapshot: &Connection,
        catalog_snapshot: &Connection,
        original_device_inode: (u64, u64),
    ) -> Result<()> {
        let scope = HOST_CATALOG_SCOPE;
        if !owner_snapshot.is_readonly(rusqlite::MAIN_DB)?
            || !catalog_snapshot.is_readonly(rusqlite::MAIN_DB)?
            || legacy_owner::host_catalog_ownership_fenced(&self.inner.root)?
            || owner::Lifecycle::deleted(owner_snapshot, scope)?
        {
            return Err(FeatureStorageError::Identity(
                "Host catalog ownership snapshot is not eligible".into(),
            ));
        }
        let binding = owner::Lifecycle::current_binding(owner_snapshot, scope, "catalog")?
            .ok_or_else(|| {
                FeatureStorageError::Identity("no current Host catalog ownership record".into())
            })?;
        if (binding.device, binding.inode) != original_device_inode {
            return Err(FeatureStorageError::Identity(
                "retained catalog is not the owned physical database".into(),
            ));
        }
        binding.check_database(catalog_snapshot)
    }

    /// Restricts storage to a Host-issued scope.
    /// A scope is a physical sharing boundary; it creates no Workspace record or model authorization credentials.
    /// The same API supports Backend Workspace IDs and persistent local Host scope IDs.
    pub fn scope(&self, scope_id: &str) -> Result<ScopedFeatureStorage> {
        Ok(ScopedFeatureStorage {
            manager: self.clone(),
            scope_id: validate_identifier("Storage scope", scope_id)?.to_string(),
        })
    }

    /// Backend compatibility alias; does not create or require a Workspace.
    pub fn workspace(&self, scope_id: &str) -> Result<ScopedFeatureStorage> {
        self.scope(scope_id)
    }

    /// Registers a schema once per manager. The returned registration is reusable across scopes.
    /// Rejects duplicate and foreign-manager registrations, fixing the migration plan used on open.
    pub fn register(&self, registration: FeatureRegistration) -> Result<RegisteredFeature> {
        let feature_id = validate_identifier("Feature", registration.feature_id)?.to_string();
        validate_migrations(
            &feature_id,
            registration.migrations,
            registration.history_validation.is_some(),
        )?;
        if let Some(baseline) = registration.baseline
            && !registration
                .migrations
                .iter()
                .any(|m| m.version == baseline.version && m.name == baseline.name)
        {
            return Err(FeatureStorageError::InvalidMigrationPlan {
                feature: feature_id,
                detail: "baseline identity must occur in the migration plan".into(),
            });
        }
        let mut state = self.lock_state()?;
        ensure_running(&state)?;
        if state.registrations.contains_key(&feature_id) {
            return Err(FeatureStorageError::FeatureAlreadyRegistered(feature_id));
        }
        state.registrations.insert(feature_id.clone(), registration);
        Ok(RegisteredFeature {
            manager_id: self.inner.id,
            feature_id,
            #[cfg(feature = "test-support")]
            observation: Arc::default(),
        })
    }

    /// Stops admission, waits for operations holding connection locks, and closes all managed connections.
    /// Retained handles also fail thereafter, so writes after shutdown cannot be treated as successful.
    pub fn shutdown(&self) -> Result<()> {
        let connections = {
            let mut state = self.lock_state()?;
            if !state.running {
                return Ok(());
            }
            state.running = false;
            let connections = state
                .connections
                .values()
                .filter_map(Weak::upgrade)
                .collect::<Vec<_>>();
            for connection in &connections {
                connection.fence();
            }
            state.connections.clear();
            connections
        };
        for connection in connections {
            connection.close()?;
        }
        Ok(())
    }

    fn check_registration(&self, registration: &RegisteredFeature) -> Result<()> {
        if registration.manager_id != self.inner.id {
            return Err(FeatureStorageError::ForeignRegistration);
        }
        let state = self.lock_state()?;
        ensure_running(&state)?;
        if !state.registrations.contains_key(&registration.feature_id) {
            return Err(FeatureStorageError::FeatureNotRegistered(
                registration.feature_id.clone(),
            ));
        }
        Ok(())
    }

    fn open(&self, scope_id: &str, registration: &RegisteredFeature) -> Result<FeatureDatabase> {
        self.open_with_directory_sync(scope_id, registration, sync_directory)
    }

    fn open_with_directory_sync(
        &self,
        scope_id: &str,
        registration: &RegisteredFeature,
        mut sync: impl FnMut(&Path) -> std::io::Result<()>,
    ) -> Result<FeatureDatabase> {
        self.check_registration(registration)?;
        // A Host request for initial provisioning is not past ownership evidence.
        // Existing unbound files require explicit adoption. Missing bound files
        // never become a request to create a replacement database.
        let lifecycle = self.lifecycle(scope_id);
        let lease = lifecycle.lock(false)?;
        let mut binding = lifecycle.lookup(scope_id, &registration.feature_id)?;
        let _lease = if binding.is_none() {
            drop(lease);
            let exclusive = lifecycle.lock(true)?;
            binding = lifecycle.lookup(scope_id, &registration.feature_id)?;
            exclusive
        } else {
            lease
        };
        self.open_locked(scope_id, registration, binding, None, &mut sync)
    }

    fn lifecycle(&self, scope_id: &str) -> owner::Lifecycle {
        owner::Lifecycle {
            root: self.inner.root.clone(),
            scope: scope_id.into(),
            established: self.inner.lifecycle_established.clone(),
            #[cfg(feature = "test-support")]
            observation: self.inner.lifecycle_observation.clone(),
        }
    }

    fn open_locked(
        &self,
        scope_id: &str,
        registration: &RegisteredFeature,
        binding: Option<owner::Binding>,
        admission: Option<Admission<'_>>,
        sync: &mut impl FnMut(&Path) -> std::io::Result<()>,
    ) -> Result<FeatureDatabase> {
        if registration.manager_id != self.inner.id {
            return Err(FeatureStorageError::ForeignRegistration);
        }
        let key = (scope_id.to_string(), registration.feature_id.clone());
        let mut state = self.lock_state()?;
        ensure_running(&state)?;
        if state.maintenance.contains(scope_id) || state.deletion_fences.contains(scope_id) {
            return Err(FeatureStorageError::ScopeMaintenance(scope_id.to_string()));
        }
        let migrations = state
            .registrations
            .get(&registration.feature_id)
            .copied()
            .ok_or_else(|| {
                FeatureStorageError::FeatureNotRegistered(registration.feature_id.clone())
            })?;
        if admission.is_none() {
            if let Some(connection) = state.connections.get(&key).and_then(Weak::upgrade) {
                let handle = FeatureDatabase { inner: connection };
                handle.inner.verify()?;
                return Ok(handle);
            }
        }
        let path = self
            .feature_dir(scope_id)
            .join(format!("{}.sqlite", registration.feature_id));
        let lifecycle = self.lifecycle(scope_id);
        let newly_bound = binding.is_none();
        let binding = if let Some(binding) = binding {
            binding.check_file(&path)?;
            binding
        } else {
            #[cfg(feature = "test-support")]
            let mut counted_sync = |path: &Path| {
                registration.observation.sync_attempt();
                let result = sync(path);
                if result.is_ok() {
                    registration.observation.sync_success();
                }
                result
            };
            #[cfg(feature = "test-support")]
            let sync = &mut counted_sync;
            let target = owner::ReservationPath::prepare_feature(&path, sync)?;
            if let Some(admission) = admission {
                lifecycle.reserve(
                    scope_id,
                    &registration.feature_id,
                    target,
                    admission.request(),
                    admission.kind(),
                    admission.evidence(),
                )?
            } else {
                lifecycle.reserve(
                    scope_id,
                    &registration.feature_id,
                    target,
                    &format!("initial:{scope_id}:{}", registration.feature_id),
                    "provision",
                    "Host initial provisioning",
                )?
            }
        };
        #[cfg(feature = "test-support")]
        registration.observation.open_attempt();
        let mut connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        #[cfg(feature = "test-support")]
        registration.observation.open_success();
        configure_connection(&connection)?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(Admission::Adopt { validate, .. }) = admission {
            validate(&tx)?;
        }
        if !newly_bound {
            binding.check_database(&tx)?;
        }
        migrate(&tx, &registration.feature_id, migrations)?;
        binding.persist(&tx)?;
        tx.commit()?;
        lifecycle
            .complete(&binding)
            .map_err(|error| binding.unknown(error))?;
        #[cfg(feature = "test-support")]
        registration.observation.initialized();
        let connection = Arc::new(FeatureDatabaseInner {
            scope_id: scope_id.to_string(),
            feature_id: registration.feature_id.clone(),
            accepting_operations: Arc::new(AtomicBool::new(true)),
            query_only: false,
            connection: Mutex::new(Some(connection)),
            root: self.inner.root.clone(),
            lifecycle_established: self.inner.lifecycle_established.clone(),
            #[cfg(feature = "test-support")]
            lifecycle_observation: self.inner.lifecycle_observation.clone(),
            path,
            binding,
        });
        state.connections.insert(key, Arc::downgrade(&connection));
        Ok(FeatureDatabase { inner: connection })
    }

    fn backup_scope(&self, scope_id: &str, destination: &Path) -> Result<()> {
        let lifecycle = self.lifecycle(scope_id);
        let _lease = lifecycle.lock(false)?;
        if lifecycle.fenced(scope_id)? {
            return Err(FeatureStorageError::ScopeMaintenance(scope_id.into()));
        }
        // Keep manager lifecycle and deletion/restore mutually exclusive for the
        // duration. Feature transactions use SQLite's online backup snapshot rules.
        let state = self.lock_state()?;
        ensure_running(&state)?;
        if state.maintenance.contains(scope_id) || state.deletion_fences.contains(scope_id) {
            return Err(FeatureStorageError::ScopeMaintenance(scope_id.to_string()));
        }
        if destination.exists() {
            return Err(FeatureStorageError::DestinationExists(
                destination.display().to_string(),
            ));
        }
        let feature_ids = list_feature_databases(&self.feature_dir(scope_id))?;
        let parent = destination.parent().ok_or_else(|| {
            FeatureStorageError::Operation(format!(
                "snapshot destination `{}` has no parent",
                destination.display()
            ))
        })?;
        fs::create_dir_all(parent)?;
        let temporary = temporary_sibling(destination, "backup")?;
        let result = (|| {
            let temporary_features = temporary.join("features");
            fs::create_dir_all(&temporary_features)?;
            for feature_id in &feature_ids {
                backup_database(
                    &self
                        .feature_dir(scope_id)
                        .join(format!("{feature_id}.sqlite")),
                    &temporary_features.join(format!("{feature_id}.sqlite")),
                )?;
            }
            fs::write(
                temporary.join(SNAPSHOT_MANIFEST),
                snapshot_manifest(scope_id, &feature_ids),
            )?;
            fs::rename(&temporary, destination)?;
            Ok(())
        })();
        drop(state);
        if result.is_err() {
            let _ = fs::remove_dir_all(&temporary);
        }
        result
    }

    fn restore_scope(
        &self,
        scope_id: &str,
        snapshot: &Path,
        source: &ScopedFeatureStorage,
    ) -> Result<()> {
        self.restore_scope_with_copy(scope_id, snapshot, source, backup_database)
    }

    fn restore_scope_with_copy(
        &self,
        scope_id: &str,
        snapshot: &Path,
        source: &ScopedFeatureStorage,
        mut copy: impl FnMut(&Path, &Path) -> Result<()>,
    ) -> Result<()> {
        if source.scope_id != scope_id {
            return Err(FeatureStorageError::Identity(
                "restore source scope differs".into(),
            ));
        }
        // Canonical roots define a deterministic order for a cross-owner copy.
        // Same-owner recovery needs one exclusive lease, not a shared-to-exclusive upgrade.
        let source_root = fs::canonicalize(&source.manager.inner.root)?;
        durable_create_directory(&self.inner.root, &mut sync_directory)?;
        let target_root = fs::canonicalize(&self.inner.root)?;
        let source_lifecycle = source.manager.lifecycle(scope_id);
        let lifecycle = self.lifecycle(scope_id);
        let (_source_lease, _target_lease) = if source_root == target_root {
            (None, lifecycle.lock(true)?)
        } else if source_root < target_root {
            (Some(source_lifecycle.lock(false)?), lifecycle.lock(true)?)
        } else {
            let target = lifecycle.lock(true)?;
            (Some(source_lifecycle.lock(false)?), target)
        };
        if lifecycle.fenced_for_restore(scope_id)? {
            return Err(FeatureStorageError::ScopeMaintenance(scope_id.into()));
        }
        let feature_ids = read_snapshot_manifest(snapshot, scope_id)?;
        // Hold the source erasure fence through target publication. A fresh root
        // or an old snapshot cannot erase this source-owner dependency.
        if source_lifecycle.fenced_for_restore(scope_id)? {
            return Err(FeatureStorageError::ScopeMaintenance(scope_id.into()));
        }
        // Length-prefixed provenance avoids ambiguous request/manifest concatenation.
        let mut evidence = String::new();
        let mut field = |value: &str| {
            evidence.push_str(&format!("{}:{value}", value.len()));
        };
        let path_key = |path: &Path| {
            path.as_os_str()
                .as_encoded_bytes()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        field(&path_key(&source_root));
        field(&path_key(&fs::canonicalize(snapshot)?));
        field(&fs::read_to_string(snapshot.join(SNAPSHOT_MANIFEST))?);
        for feature in &feature_ids {
            let (physical, request) = source_lifecycle.verify_snapshot(
                scope_id,
                feature,
                &snapshot.join("features").join(format!("{feature}.sqlite")),
            )?;
            field(feature);
            field(&physical);
            field(&request);
        }
        self.begin_maintenance(scope_id, true)?;
        let scope_dir = self.scope_dir(scope_id);
        let temporary = self.inner.root.join(format!(".restore-{scope_id}"));
        let result = (|| {
            lifecycle.reserve_restore(scope_id, &evidence, &temporary, &scope_dir)?;
            if scope_dir.exists() {
                // Rename/receipt response loss: only this exact saved restore
                // may reconcile the published inode. An unrelated existing
                // destination never becomes adoption authority.
                for feature_id in &feature_ids {
                    let request = format!("restore:{scope_id}:{feature_id}:{evidence}");
                    if lifecycle.request_kind(&request)?.as_deref() != Some("restore") {
                        return Err(FeatureStorageError::DestinationExists(
                            scope_dir.display().to_string(),
                        ));
                    }
                    let path = scope_dir
                        .join("features")
                        .join(format!("{feature_id}.sqlite"));
                    let binding = lifecycle.reserve(
                        scope_id,
                        feature_id,
                        owner::ReservationPath::new(&path),
                        &request,
                        "restore",
                        &evidence,
                    )?;
                    let connection =
                        Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
                    binding.check_database(&connection)?;
                    lifecycle.complete(&binding)?;
                }
                lifecycle.publish_restore(scope_id, &evidence)?;
                return Ok(());
            }
            let temporary_features = temporary.join("features");
            fs::create_dir_all(&temporary_features)?;
            let mut bindings = Vec::new();
            for feature_id in &feature_ids {
                let target = temporary_features.join(format!("{feature_id}.sqlite"));
                if !target.exists() {
                    // SQLite may create an empty destination before copying. Only
                    // the verified-copy rename promotes it to reusable staging.
                    let copying = temporary_features.join(format!("{feature_id}.copying"));
                    copy(
                        &snapshot
                            .join("features")
                            .join(format!("{feature_id}.sqlite")),
                        &copying,
                    )?;
                    source_lifecycle.verify_snapshot(scope_id, feature_id, &copying)?;
                    fs::rename(&copying, &target)?;
                    sync_directory(&temporary_features)?;
                }
                let request = format!("restore:{scope_id}:{feature_id}:{evidence}");
                let binding = lifecycle.reserve(
                    scope_id,
                    feature_id,
                    owner::ReservationPath::new(&target),
                    &request,
                    "restore",
                    &evidence,
                )?;
                let mut connection =
                    Connection::open_with_flags(&target, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
                configure_connection(&connection)?;
                verify_database(&connection)?;
                if binding.check_database(&connection).is_err() {
                    source_lifecycle.verify_snapshot(scope_id, feature_id, &target)?;
                }
                binding.restore_identity(&mut connection)?;
                bindings.push(binding);
            }
            legacy_owner::restore_marker(&self.inner.root, scope_id, &temporary)?;
            sync_directory(&temporary_features)?;
            sync_directory(&temporary)?;
            fs::rename(&temporary, &scope_dir)?;
            sync_directory(&self.inner.root)?;
            for binding in &bindings {
                lifecycle
                    .complete(binding)
                    .map_err(|error| binding.unknown(error))?;
            }
            lifecycle.publish_restore(scope_id, &evidence)?;
            Ok(())
        })();
        // Failed/pending restore is retained for exact reconciliation, not
        // deleted and recreated as if its physical side effects never happened.
        self.end_maintenance(scope_id)?;
        result
    }

    fn delete_scope(&self, scope_id: &str) -> Result<()> {
        let lifecycle = self.lifecycle(scope_id);
        let _lease = lifecycle.lock(true)?;
        lifecycle.delete(scope_id)?;
        let connections = {
            let mut state = self.lock_state()?;
            ensure_running(&state)?;
            if state.maintenance.contains(scope_id) {
                return Err(FeatureStorageError::ScopeMaintenance(scope_id.to_string()));
            }
            // The fence intentionally survives physical removal. Workspace deletion
            // is finalized in the Server DB immediately afterwards; keeping this
            // admission fence prevents a cached API/background task from recreating
            // Feature files in that gap. A retry is idempotently admitted.
            state.deletion_fences.insert(scope_id.to_string());
            let connections = state
                .connections
                .iter()
                .filter(|((candidate, _), _)| candidate == scope_id)
                .filter_map(|(_, connection)| connection.upgrade())
                .collect::<Vec<_>>();
            for connection in &connections {
                connection.fence();
            }
            state
                .connections
                .retain(|(candidate, _), _| candidate != scope_id);
            connections
        };
        for connection in connections {
            connection.close()?;
        }
        match fs::remove_dir_all(self.scope_dir(scope_id)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn begin_maintenance(
        &self,
        scope_id: &str,
        require_no_connections: bool,
    ) -> Result<Vec<Arc<FeatureDatabaseInner>>> {
        let mut state = self.lock_state()?;
        ensure_running(&state)?;
        if state.deletion_fences.contains(scope_id)
            || !state.maintenance.insert(scope_id.to_string())
        {
            return Err(FeatureStorageError::ScopeMaintenance(scope_id.to_string()));
        }
        let connections = state
            .connections
            .iter()
            .filter(|((candidate, _), _)| candidate == scope_id)
            .filter_map(|(_, connection)| connection.upgrade())
            .collect::<Vec<_>>();
        if require_no_connections && !connections.is_empty() {
            state.maintenance.remove(scope_id);
            return Err(FeatureStorageError::Operation(format!(
                "cannot restore storage scope `{scope_id}` while Feature databases are open"
            )));
        }
        state
            .connections
            .retain(|(candidate, _), _| candidate != scope_id);
        Ok(connections)
    }

    fn end_maintenance(&self, scope_id: &str) -> Result<()> {
        let mut state = self.lock_state()?;
        state.maintenance.remove(scope_id);
        Ok(())
    }

    fn scope_dir(&self, scope_id: &str) -> PathBuf {
        self.inner.root.join(scope_id)
    }

    fn feature_dir(&self, scope_id: &str) -> PathBuf {
        self.scope_dir(scope_id).join("features")
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, FeatureStorageState>> {
        self.inner.state.lock().map_err(|_| {
            FeatureStorageError::Operation("Feature storage state lock was poisoned".to_string())
        })
    }
}

impl Drop for FeatureStorageInner {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.running = false;
            for connection in state.connections.values().filter_map(Weak::upgrade) {
                let _ = connection.close();
            }
            state.connections.clear();
        }
    }
}

/// Feature storage restricted to a Host scope. Scope identity denotes only a storage boundary.
#[derive(Clone)]
pub struct ScopedFeatureStorage {
    manager: FeatureStorage,
    scope_id: String,
}

/// Compatibility name for Backend callers. New Hosts use [`ScopedFeatureStorage`].
pub type WorkspaceFeatureStorage = ScopedFeatureStorage;

impl ScopedFeatureStorage {
    /// Manager-wide lifecycle totals, including other scopes and retained handles.
    /// This scope handle neither filters the observation nor changes storage I/O.
    #[cfg(feature = "test-support")]
    pub fn lifecycle_observation(&self) -> LifecycleObservation {
        self.manager.lifecycle_observation()
    }

    /// Take the existing exclusive scope lease without waiting or opening a DB.
    /// For Host authority changes that must exclude in-flight Feature effects
    /// (which hold the shared lease through commit). No recursive scope access.
    pub fn try_exclusive_effect_fence(&self) -> Result<fs::File> {
        self.manager.lifecycle(&self.scope_id).try_lock_exclusive()
    }

    pub fn scope_id(&self) -> &str {
        &self.scope_id
    }

    /// Backend compatibility alias for the storage-scope identifier.
    pub fn workspace_id(&self) -> &str {
        &self.scope_id
    }

    pub fn register(&self, registration: FeatureRegistration) -> Result<RegisteredFeature> {
        self.manager.register(registration)
    }

    /// Reuses a managed connection, validating and applying migrations on first open.
    /// Serializes concurrent opens within a manager; SQLite serializes migration writers across managers.
    /// Syncs metadata-directory ancestors before opening SQLite. DB/WAL sync alone cannot
    /// persist links to newly created ancestors, so a sync failure prevents connection registration.
    pub fn open(&self, registration: &RegisteredFeature) -> Result<FeatureDatabase> {
        self.manager.open(&self.scope_id, registration)
    }

    /// Observes the current completed ownership identity without provisioning or
    /// adoption. Consumers can bind a new intent to this value, then pass it to
    /// `open_existing` on every resume; a replacement between the calls is rejected.
    pub fn existing_identity(&self, registration: &RegisteredFeature) -> Result<DatabaseIdentity> {
        self.manager.check_registration(registration)?;
        if !self.manager.inner.root.join(".owner.sqlite").is_file() {
            return Err(FeatureStorageError::Identity(
                "expected ownership record is missing".into(),
            ));
        }
        let lifecycle = self.manager.lifecycle(&self.scope_id);
        let _lease = lifecycle.lock(false)?;
        let binding = lifecycle
            .lookup(&self.scope_id, &registration.feature_id)?
            .ok_or_else(|| FeatureStorageError::Identity("no completed ownership record".into()))?;
        let path = self
            .manager
            .feature_dir(&self.scope_id)
            .join(format!("{}.sqlite", registration.feature_id));
        binding.check_file(&path)?;
        Ok(binding.identity)
    }

    /// Returns the path to capture offline; this observes no ownership and
    /// does not open or provision any files. Check the capture with
    /// [`Self::verify_captured_database`] before using it as evidence.
    pub fn database_path_for_capture(&self, feature: &str) -> Result<PathBuf> {
        let feature = validate_identifier("Feature", feature)?;
        Ok(self
            .manager
            .feature_dir(&self.scope_id)
            .join(format!("{feature}.sqlite")))
    }

    /// Verify a private, read-only capture against completed ownership, not
    /// just the database's self-reported identity. The caller must fence old
    /// writers and recheck both captures before publishing a result.
    pub fn verify_captured_database(
        &self,
        feature: &str,
        owner: &Connection,
        database: &Connection,
        original_device_inode: (u64, u64),
    ) -> Result<()> {
        let feature = validate_identifier("Feature", feature)?;
        let scope = &self.scope_id;
        if !owner.is_readonly(rusqlite::MAIN_DB)?
            || !database.is_readonly(rusqlite::MAIN_DB)?
            || owner::Lifecycle::deleted(owner, scope)?
        {
            return Err(FeatureStorageError::Identity(
                "ineligible Feature database capture".into(),
            ));
        }
        let binding = owner::Lifecycle::current_binding(owner, scope, feature)?
            .ok_or_else(|| FeatureStorageError::Identity("no completed ownership record".into()))?;
        if (binding.device, binding.inode) != original_device_inode {
            return Err(FeatureStorageError::Identity(
                "captured file differs from completed ownership".into(),
            ));
        }
        binding.check_database(database)
    }

    /// Opens only an already-owned DB. Missing files and unfinished adoption
    /// never become requests to create a replacement.
    pub fn open_existing(
        &self,
        registration: &RegisteredFeature,
        expected: &DatabaseIdentity,
    ) -> Result<FeatureDatabase> {
        self.manager.check_registration(registration)?;
        if !self.manager.inner.root.join(".owner.sqlite").is_file() {
            return Err(FeatureStorageError::Identity(
                "expected ownership record is missing".into(),
            ));
        }
        if expected.scope != self.scope_id || expected.feature != registration.feature_id {
            return Err(FeatureStorageError::Identity(
                "expected Workspace/Feature differs".into(),
            ));
        }
        let lifecycle = self.manager.lifecycle(&self.scope_id);
        let _lease = lifecycle.lock(false)?;
        let binding = lifecycle
            .lookup(&self.scope_id, &registration.feature_id)?
            .ok_or_else(|| FeatureStorageError::Identity("no completed ownership record".into()))?;
        if binding.identity != *expected {
            return Err(FeatureStorageError::Identity(
                "expected physical DB differs".into(),
            ));
        }
        self.manager.open_locked(
            &self.scope_id,
            registration,
            Some(binding),
            None,
            &mut sync_directory,
        )
    }

    /// Host-authorized adoption, not inferred from existence. Validate persisted
    /// domain attribution and supported shape in the same identity transaction.
    /// Exact retries reconcile the reserved inode/UUID after response loss.
    pub fn adopt_existing(
        &self,
        registration: &RegisteredFeature,
        request: &str,
        authority_evidence: &str,
        validate: impl Fn(&Transaction<'_>) -> Result<()>,
    ) -> Result<FeatureDatabase> {
        self.manager.check_registration(registration)?;
        check_admission(request, authority_evidence)?;
        let lifecycle = self.manager.lifecycle(&self.scope_id);
        let _lease = lifecycle.lock(true)?;
        self.manager.open_locked(
            &self.scope_id,
            registration,
            None,
            Some(Admission::Adopt {
                request,
                evidence: authority_evidence,
                validate: &validate,
            }),
            &mut sync_directory,
        )
    }

    /// Explicit new provisioning. An existing unbound file is never adopted.
    /// The Host authenticates this operation before supplying its stable request.
    pub fn provision(
        &self,
        registration: &RegisteredFeature,
        request: &str,
        authority_evidence: &str,
    ) -> Result<FeatureDatabase> {
        self.manager.check_registration(registration)?;
        check_admission(request, authority_evidence)?;
        let lifecycle = self.manager.lifecycle(&self.scope_id);
        let _lease = lifecycle.lock(true)?;
        self.manager.open_locked(
            &self.scope_id,
            registration,
            None,
            Some(Admission::Provision {
                request,
                evidence: authority_evidence,
            }),
            &mut sync_directory,
        )
    }

    /// Validate optional storage for a lifecycle consumer without authorizing
    /// adoption or provisioning. Existing files require completed physical
    /// ownership; missing bound files fail closed. This is not an open permit:
    /// subsequent database access must still validate stored identity and fences.
    pub fn verify_owned_if_present(&self, registration: &RegisteredFeature) -> Result<()> {
        self.manager.check_registration(registration)?;
        if !self.manager.inner.root.try_exists()? {
            return Ok(());
        }
        let lifecycle = self.manager.lifecycle(&self.scope_id);
        let _lease = lifecycle.lock(false)?;
        let path = self
            .manager
            .feature_dir(&self.scope_id)
            .join(format!("{}.sqlite", registration.feature_id));
        if let Some(binding) = lifecycle.lookup(&self.scope_id, &registration.feature_id)? {
            binding.check_file(&path)?;
        } else if path.try_exists()? {
            return Err(FeatureStorageError::Identity(
                "lifecycle consumer cannot adopt unowned Feature storage".into(),
            ));
        }
        Ok(())
    }

    /// Host startup compatibility for a registered optional Feature. Does not
    /// provision missing optional storage. An existing legacy DB still requires
    /// explicit adoption authority and persisted attribution validation.
    pub fn adopt_legacy_if_present(
        &self,
        registration: &RegisteredFeature,
        request: &str,
        authority_evidence: &str,
        validate_existing: impl Fn(&Transaction<'_>) -> Result<()>,
    ) -> Result<()> {
        self.manager.check_registration(registration)?;
        check_admission(request, authority_evidence)?;
        let path = self
            .manager
            .feature_dir(&self.scope_id)
            .join(format!("{}.sqlite", registration.feature_id));
        if !self.manager.inner.root.exists() {
            return Ok(());
        }
        let lifecycle = self.manager.lifecycle(&self.scope_id);
        let _lease = lifecycle.lock(true)?;
        if let Some(binding) = lifecycle.lookup(&self.scope_id, &registration.feature_id)? {
            binding.check_file(&path)?;
            return Ok(());
        }
        if !path.exists() {
            return Ok(());
        }
        self.manager.open_locked(
            &self.scope_id,
            registration,
            None,
            Some(Admission::Adopt {
                request,
                evidence: authority_evidence,
                validate: &validate_existing,
            }),
            &mut sync_directory,
        )?;
        Ok(())
    }

    /// Backs up each Feature DB, including disabled/unregistered ones, using SQLite online backup.
    /// Avoids file copies that omit WAL; checks integrity and foreign keys before publishing by rename.
    /// Each DB is internally consistent, but no common-point snapshot across DBs or Host authority is guaranteed.
    /// Blobs outside the DB are not saved, so this is not a complete Drive backup.
    pub fn backup(&self, destination: impl AsRef<Path>) -> Result<()> {
        self.manager
            .backup_scope(&self.scope_id, destination.as_ref())
    }

    /// Restores a snapshot only into an uncreated scope with no connections.
    /// Rejects scope mismatches and corrupt DBs; publishes the validated temporary directory by rename.
    /// Restores using this same owner's retained source receipts and erasure fence.
    /// A missing DB can be recovered; explicit erasure cannot be undone.
    pub fn restore(&self, snapshot: impl AsRef<Path>) -> Result<()> {
        self.manager
            .restore_scope(&self.scope_id, snapshot.as_ref(), self)
    }

    /// Copies a snapshot from an explicitly selected source owner. Host authorization
    /// remains required; source provenance is not itself a domain grant. The source
    /// owner's deletion fence is held and checked even when the target root is new.
    pub fn restore_from(
        &self,
        snapshot: impl AsRef<Path>,
        source: &ScopedFeatureStorage,
    ) -> Result<()> {
        self.manager
            .restore_scope(&self.scope_id, snapshot.as_ref(), source)
    }

    /// Closes connections and deletes only this storage tree. Retries are idempotent.
    /// Keeps a durable fence shared by all managers/processes; restore cannot clear it.
    pub fn delete(&self) -> Result<()> {
        self.manager.delete_scope(&self.scope_id)
    }

    pub fn shutdown(&self) -> Result<()> {
        self.manager.shutdown()
    }
}

/// Host-managed synchronous SQLite connection. Async callers use a blocking executor.
/// Domain repositories retain this handle and never pass connections or SQL to Workers/Runtimes.
/// Locks serialize operations and shutdown on each connection; deletion/shutdown fences are checked before and after locking.
#[derive(Clone)]
pub struct FeatureDatabase {
    inner: Arc<FeatureDatabaseInner>,
}

/// Short-lived shared physical lifecycle lease. Cooperating maintenance in any
/// manager/process waits until drop. It pins a verified DB, not current domain
/// permission, and must not be held across a long Job/network wait.
pub struct DatabaseGuard<'a> {
    database: &'a FeatureDatabase,
    _lease: fs::File,
}

impl DatabaseGuard<'_> {
    pub fn identity(&self) -> &DatabaseIdentity {
        self.database.identity()
    }
}

/// Native writer reservation on a separately owned connection. It prevents other
/// connections/processes from changing authority while another database commits an
/// effect. It is not a distributed atomic transaction and performs no domain writes.
pub struct DatabaseWriterFence {
    connection: Connection,
    _lease: fs::File,
}
impl DatabaseWriterFence {
    /// Read current authority through the already reserved native transaction;
    /// opening another writer transaction here would contend with this fence.
    pub fn with_connection<T, E>(
        &self,
        read: impl FnOnce(&Connection) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        read(&self.connection)
    }
}
impl Drop for DatabaseWriterFence {
    fn drop(&mut self) {
        let _ = self.connection.execute_batch("ROLLBACK");
    }
}

struct FeatureDatabaseInner {
    scope_id: String,
    feature_id: String,
    accepting_operations: Arc<AtomicBool>,
    query_only: bool,
    connection: Mutex<Option<Connection>>,
    root: PathBuf,
    lifecycle_established: Arc<owner::EstablishedLocks>,
    #[cfg(feature = "test-support")]
    lifecycle_observation: Arc<lifecycle_observation::Counters>,
    path: PathBuf,
    binding: owner::Binding,
}

impl FeatureDatabase {
    /// Observes the shutdown fence without waiting for a held connection.
    /// This snapshot proves neither close completion nor permission to use the DB.
    #[cfg(feature = "test-support")]
    pub fn is_accepting_operations(&self) -> bool {
        self.inner.accepting_operations.load(Ordering::Acquire)
    }

    /// Independent, identity-checked read connection for nested authority checks.
    /// The caller must retain the original native authority transaction across its
    /// use: this reader grants neither a writer reservation nor a stable policy.
    /// It shares owner shutdown and uses SQLite read-only mode, so it cannot be
    /// upgraded into a writer or deadlock by reentering the owner's connection.
    pub fn query_reader(&self) -> Result<Self> {
        self.inner.ensure_accepting()?;
        let lifecycle = owner::Lifecycle {
            root: self.inner.root.clone(),
            scope: self.inner.scope_id.clone(),
            established: self.inner.lifecycle_established.clone(),
            #[cfg(feature = "test-support")]
            observation: self.inner.lifecycle_observation.clone(),
        };
        let _lease = lifecycle.lock(false)?;
        require_legacy_catalog(&self.inner.root, &self.inner.scope_id)?;
        let connection =
            Connection::open_with_flags(&self.inner.path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        connection.busy_timeout(BUSY_TIMEOUT)?;
        connection.pragma_update(None, "query_only", true)?;
        lifecycle.verify(&self.inner.binding, &self.inner.path, &connection)?;
        Ok(Self {
            inner: Arc::new(FeatureDatabaseInner {
                scope_id: self.inner.scope_id.clone(),
                feature_id: self.inner.feature_id.clone(),
                accepting_operations: self.inner.accepting_operations.clone(),
                query_only: true,
                connection: Mutex::new(Some(connection)),
                root: self.inner.root.clone(),
                lifecycle_established: self.inner.lifecycle_established.clone(),
                #[cfg(feature = "test-support")]
                lifecycle_observation: self.inner.lifecycle_observation.clone(),
                path: self.inner.path.clone(),
                binding: self.inner.binding.clone(),
            }),
        })
    }

    /// Pins identity and reserves the native writer after any preceding lock wait.
    /// Existing owner connections remain usable for reads, never writes. Acquire
    /// effect-DB admission first, then this authority reservation, in a fixed order.
    pub fn writer_fence(&self) -> Result<DatabaseWriterFence> {
        if self.inner.query_only {
            return Err(FeatureStorageError::operation(
                "query readers cannot reserve writers",
            ));
        }
        let lifecycle = owner::Lifecycle {
            root: self.inner.root.clone(),
            scope: self.inner.scope_id.clone(),
            established: self.inner.lifecycle_established.clone(),
            #[cfg(feature = "test-support")]
            observation: self.inner.lifecycle_observation.clone(),
        };
        let lease = lifecycle.lock(false)?;
        require_legacy_catalog(&self.inner.root, &self.inner.scope_id)?;
        self.inner.ensure_accepting()?;
        let connection =
            Connection::open_with_flags(&self.inner.path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        connection.busy_timeout(BUSY_TIMEOUT)?;
        connection.execute_batch("BEGIN IMMEDIATE")?;
        lifecycle.verify(&self.inner.binding, &self.inner.path, &connection)?;
        self.inner.ensure_accepting()?;
        Ok(DatabaseWriterFence {
            connection,
            _lease: lease,
        })
    }

    pub fn identity(&self) -> &DatabaseIdentity {
        &self.inner.binding.identity
    }

    /// Pins the checked DB for a short release decision. Retain only the identity
    /// across long Job waits and reacquire/recheck current authority on resume.
    pub fn with_identity<T>(
        &self,
        expected: &DatabaseIdentity,
        operation: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        if self.identity() != expected {
            return Err(FeatureStorageError::Identity(
                "authorization targets another DB".into(),
            ));
        }
        self.with_connection(operation)
    }

    pub fn guard(&self, expected: &DatabaseIdentity) -> Result<DatabaseGuard<'_>> {
        if self.identity() != expected {
            return Err(FeatureStorageError::Identity(
                "authorization targets another DB".into(),
            ));
        }
        let lease = owner::Lifecycle {
            root: self.inner.root.clone(),
            scope: self.inner.scope_id.clone(),
            established: self.inner.lifecycle_established.clone(),
            #[cfg(feature = "test-support")]
            observation: self.inner.lifecycle_observation.clone(),
        }
        .lock(false)?;
        self.inner.ensure_accepting()?;
        self.inner.verify()?;
        Ok(DatabaseGuard {
            database: self,
            _lease: lease,
        })
    }

    pub fn scope_id(&self) -> &str {
        &self.inner.scope_id
    }

    /// Backend compatibility alias for the storage-scope identifier.
    pub fn workspace_id(&self) -> &str {
        &self.inner.scope_id
    }

    pub fn feature_id(&self) -> &str {
        &self.inner.feature_id
    }

    /// Executes a Feature-owned read/query while serializing use of the managed
    /// connection. The connection never leaves trusted Host Rust code.
    pub fn with_connection<T>(
        &self,
        operation: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        self.try_with_connection(operation)
    }

    /// Variant of [`Self::with_connection`] that lets a typed Feature repository
    /// retain its own domain errors without encoding them as storage strings.
    pub fn try_with_connection<T, E>(
        &self,
        operation: impl FnOnce(&Connection) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<FeatureStorageError>,
    {
        self.try_with_connection_mut(|connection| operation(connection))
    }

    /// Host adapter for repositories that own their transaction boundaries.
    /// The shared lifecycle guard covers the entire closure, including commit or
    /// rollback. Do not retain it across network waits or recursive storage calls.
    pub fn try_with_connection_mut<T, E>(
        &self,
        operation: impl FnOnce(&mut Connection) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<FeatureStorageError>,
    {
        let lifecycle = owner::Lifecycle {
            root: self.inner.root.clone(),
            scope: self.inner.scope_id.clone(),
            established: self.inner.lifecycle_established.clone(),
            #[cfg(feature = "test-support")]
            observation: self.inner.lifecycle_observation.clone(),
        };
        let _lease = lifecycle.lock(false).map_err(E::from)?;
        self.inner.ensure_accepting().map_err(E::from)?;
        let mut connection = self
            .inner
            .connection
            .lock()
            .map_err(|_| E::from(FeatureStorageError::DatabaseClosed))?;
        self.inner.ensure_accepting().map_err(E::from)?;
        let connection = connection
            .as_mut()
            .ok_or_else(|| E::from(FeatureStorageError::DatabaseClosed))?;
        let check = lifecycle
            .consumer_check(&self.inner.binding, &self.inner.path)
            .map_err(E::from)?;
        check.verify(connection).map_err(E::from)?;
        let result = operation(connection)?;
        check
            .verify(connection)
            .map_err(|error| E::from(self.inner.binding.unknown(error)))?;
        Ok(result)
    }

    /// Updates multiple tables within one Feature DB in an IMMEDIATE transaction.
    /// Commits after the closure succeeds; closure or commit failures never return success.
    /// Does not guarantee atomic writes with the Host control-plane DB or other Feature DBs.
    pub fn transaction<T>(
        &self,
        operation: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.try_transaction(operation)
    }

    /// Preserves the rollback, connection ownership, and fences of [`Self::transaction`],
    /// returning typed Feature domain errors without converting them to storage strings.
    pub fn try_transaction<T, E>(
        &self,
        operation: impl FnOnce(&Transaction<'_>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<FeatureStorageError>,
    {
        self.try_transaction_admitted(|_| Ok(()), operation)
    }

    /// Runs admission after the native writer lock is acquired. The returned lease
    /// remains alive through commit/rollback; it must not reenter this database.
    pub fn try_transaction_admitted<T, E, L>(
        &self,
        admission: impl FnOnce(&Transaction<'_>) -> std::result::Result<L, E>,
        operation: impl FnOnce(&Transaction<'_>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<FeatureStorageError>,
    {
        self.try_with_connection_mut(|connection| {
            let tx = connection
                .transaction_with_behavior(if self.inner.query_only {
                    TransactionBehavior::Deferred
                } else {
                    TransactionBehavior::Immediate
                })
                .map_err(FeatureStorageError::from)
                .map_err(E::from)?;
            let _admission = admission(&tx)?;
            let value = match operation(&tx) {
                Ok(value) => value,
                Err(error) => {
                    drop(tx);
                    return Err(error);
                }
            };
            tx.commit().map_err(|error| {
                E::from(self.inner.binding.unknown(FeatureStorageError::from(error)))
            })?;
            Ok(value)
        })
    }

    pub fn schema_version(&self) -> Result<u32> {
        self.with_connection(|connection| {
            connection
                .query_row(
                    &format!("SELECT COALESCE(MAX(version), 0) FROM {MIGRATION_TABLE}"),
                    [],
                    |row| row.get(0),
                )
                .map_err(Into::into)
        })
    }
}

fn require_legacy_catalog(root: &Path, scope: &str) -> Result<()> {
    if scope == HOST_CATALOG_SCOPE && legacy_owner::fenced(root, scope)? {
        return Err(FeatureStorageError::ScopeMaintenance(scope.into()));
    }
    Ok(())
}

impl FeatureDatabaseInner {
    fn verify(&self) -> Result<()> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| FeatureStorageError::DatabaseClosed)?;
        owner::Lifecycle {
            root: self.root.clone(),
            scope: self.scope_id.clone(),
            established: self.lifecycle_established.clone(),
            #[cfg(feature = "test-support")]
            observation: self.lifecycle_observation.clone(),
        }
        .verify(
            &self.binding,
            &self.path,
            connection
                .as_ref()
                .ok_or(FeatureStorageError::DatabaseClosed)?,
        )
    }

    fn ensure_accepting(&self) -> Result<()> {
        if self.accepting_operations.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(FeatureStorageError::DatabaseClosed)
        }
    }

    fn fence(&self) {
        self.accepting_operations.store(false, Ordering::Release);
    }

    fn close(&self) -> Result<()> {
        self.fence();
        let mut connection = self.connection.lock().map_err(|_| {
            FeatureStorageError::Operation("Feature database lock was poisoned".to_string())
        })?;
        connection.take();
        Ok(())
    }
}

fn check_admission(request: &str, evidence: &str) -> Result<()> {
    if request.trim().is_empty() || evidence.trim().is_empty() {
        return Err(FeatureStorageError::Identity(
            "request and Host authority evidence are required".into(),
        ));
    }
    Ok(())
}

fn validate_identifier<'a>(kind: &'static str, value: &'a str) -> Result<&'a str> {
    let valid = !value.is_empty()
        && value.len() <= MAX_IDENTIFIER_BYTES
        && value.bytes().enumerate().all(|(index, byte)| match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => true,
            b'-' | b'_' => index > 0,
            _ => false,
        });
    if !valid {
        return Err(FeatureStorageError::InvalidIdentifier {
            kind,
            value: value.to_string(),
        });
    }
    Ok(value)
}

fn validate_migrations(
    feature: &str,
    migrations: &[FeatureMigration],
    custom_history_validation: bool,
) -> Result<()> {
    let mut previous = 0;
    for (index, migration) in migrations.iter().enumerate() {
        let expected = (index + 1) as u32;
        if custom_history_validation && migration.version <= previous {
            return Err(FeatureStorageError::InvalidMigrationPlan {
                feature: feature.to_string(),
                detail: format!(
                    "versions must be nonzero and strictly increasing; found {} after {previous}",
                    migration.version
                ),
            });
        }
        if !custom_history_validation && migration.version != expected {
            return Err(FeatureStorageError::InvalidMigrationPlan {
                feature: feature.to_string(),
                detail: format!(
                    "versions must be contiguous from 1; expected {expected}, found {}",
                    migration.version
                ),
            });
        }
        if migration.name.trim().is_empty() {
            return Err(FeatureStorageError::InvalidMigrationPlan {
                feature: feature.to_string(),
                detail: format!("migration {} has an empty name", migration.version),
            });
        }
        previous = migration.version;
    }
    Ok(())
}

fn ensure_running(state: &FeatureStorageState) -> Result<()> {
    if state.running {
        Ok(())
    } else {
        Err(FeatureStorageError::ShuttingDown)
    }
}

/// Establish every link to a metadata directory before opening SQLite. FULL
/// commits cover DB/WAL and the immediate directory, not newly created ancestors.
/// Re-sync existing directories too: a failed earlier attempt may have created
/// them without persisting their links. Host paths (including symlink targets)
/// are trusted and must not be concurrently replaced by an untrusted actor.
fn durable_create_directory(
    path: &Path,
    sync: &mut impl FnMut(&Path) -> std::io::Result<()>,
) -> Result<()> {
    fs::create_dir_all(path)?;
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let resolved = fs::canonicalize(&absolute)?;
    let mut synced = HashSet::new();
    // Sync both the configured link chain and its resolved target chain. For a
    // symlinked Host root these need not have the same parent directories.
    for directory in absolute.ancestors().chain(resolved.ancestors()) {
        if synced.insert(directory.to_path_buf()) {
            sync(directory)?;
        }
    }
    Ok(())
}

fn sync_directory(path: &Path) -> std::io::Result<()> {
    fs::File::open(path)?.sync_all()
}

/// Applies the shared SQLite connection policy before migrations or transactions.
/// Enables foreign keys, WAL, and FULL synchronous commits, with bounded lock-contention waits.
/// Retries WAL initialization within the same wait limit and rejects silent fallback to another journal mode.
/// Grants neither path-selection authority nor domain schemas.
pub fn configure_connection(connection: &Connection) -> Result<()> {
    connection.busy_timeout(BUSY_TIMEOUT)?;
    connection.execute_batch(
        r#"
PRAGMA foreign_keys = ON;
PRAGMA synchronous = FULL;
PRAGMA busy_timeout = 5000;
"#,
    )?;
    // Changing journal mode takes a database-wide lock and, unlike ordinary
    // statements, may report SQLITE_BUSY immediately while another opener is
    // making the same transition. Bound retries by the same common timeout.
    let attempts = (BUSY_TIMEOUT.as_millis() / 10) as usize;
    for attempt in 0..=attempts {
        match connection.query_row("PRAGMA journal_mode = WAL", [], |row| {
            row.get::<_, String>(0)
        }) {
            Ok(mode) if mode.eq_ignore_ascii_case("wal") => return Ok(()),
            Ok(mode) => {
                return Err(FeatureStorageError::Operation(format!(
                    "SQLite refused WAL journal mode and selected `{mode}`"
                )));
            }
            Err(error) if sqlite_is_busy(&error) && attempt < attempts => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error.into()),
        }
    }
    unreachable!("bounded WAL retry loop always returns")
}

fn sqlite_is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(error, _)
            if matches!(error.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

fn migrate(
    transaction: &Transaction<'_>,
    feature_id: &str,
    registration: FeatureRegistration,
) -> Result<()> {
    let migrations = registration.migrations;
    transaction.execute_batch(&format!(
        r#"
CREATE TABLE IF NOT EXISTS {MIGRATION_TABLE} (
    version INTEGER PRIMARY KEY CHECK (version > 0),
    name TEXT NOT NULL,
    applied_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);
"#
    ))?;
    let mut statement = transaction.prepare(&format!(
        "SELECT version, name FROM {MIGRATION_TABLE} ORDER BY version"
    ))?;
    let applied = statement
        .query_map([], |row| {
            Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(statement);

    if applied.is_empty()
        && let Some(baseline) = registration.baseline
    {
        let nonempty: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*'
             AND name NOT IN ('__yoi_feature_schema_migrations', '__yoi_storage_identity', '__yoi_storage_origins', '__yoi_feature_database_identity', '__yoi_feature_provisioning_receipt'))",
            [], |row| row.get(0),
        )?;
        if nonempty {
            return Err(FeatureStorageError::MigrationHistory {
                feature: feature_id.into(),
                detail: "cannot initialize a nonempty database without migration receipts".into(),
            });
        }
        (baseline.apply)(transaction).map_err(|error| FeatureStorageError::MigrationFailed {
            feature: feature_id.into(),
            version: baseline.version,
            name: baseline.name.into(),
            detail: error.to_string(),
        })?;
        transaction.execute(
            &format!("INSERT INTO {MIGRATION_TABLE} (version,name) VALUES (?1,?2)"),
            params![baseline.version, baseline.name],
        )?;
        // Validate the initialized shape and apply future additions in this transaction.
        return migrate(transaction, feature_id, registration);
    }

    if let Some(validate) = registration.history_validation {
        for (version, name) in &applied {
            if let Some(expected) = migrations
                .iter()
                .find(|migration| migration.version == *version)
                && name != expected.name
            {
                return Err(FeatureStorageError::MigrationHistory {
                    feature: feature_id.to_string(),
                    detail: format!(
                        "stored migration {version} (`{name}`) does not match expected name `{}`",
                        expected.name
                    ),
                });
            }
        }
        validate(transaction, &applied)?;
    } else {
        let supported = migrations.last().map_or(0, |migration| migration.version);
        if let Some((actual, _)) = applied.last()
            && *actual > supported
        {
            return Err(FeatureStorageError::UnsupportedSchema {
                feature: feature_id.to_string(),
                actual: *actual,
                supported,
            });
        }
        let offset = registration
            .baseline
            .and_then(|baseline| {
                applied
                    .first()
                    .filter(|(version, name)| *version == baseline.version && name == baseline.name)
                    .and_then(|_| {
                        migrations
                            .iter()
                            .position(|m| m.version == baseline.version)
                    })
            })
            .unwrap_or(0);
        for (index, (version, name)) in applied.iter().enumerate() {
            let Some(expected) = migrations.get(index + offset) else {
                return Err(FeatureStorageError::UnsupportedSchema {
                    feature: feature_id.to_string(),
                    actual: *version,
                    supported,
                });
            };
            if *version != expected.version || name != expected.name {
                return Err(FeatureStorageError::MigrationHistory {
                    feature: feature_id.to_string(),
                    detail: format!(
                        "stored migration {version} (`{name}`) does not match expected {} (`{}`)",
                        expected.version, expected.name
                    ),
                });
            }
        }
    }

    let saved_version = applied.last().map_or(0, |(version, _)| *version);
    for migration in migrations
        .iter()
        .filter(|migration| migration.version > saved_version)
    {
        if let Err(error) = (migration.apply)(&transaction) {
            return Err(FeatureStorageError::MigrationFailed {
                feature: feature_id.to_string(),
                version: migration.version,
                name: migration.name.to_string(),
                detail: error.to_string(),
            });
        }
        transaction.execute(
            &format!("INSERT INTO {MIGRATION_TABLE} (version, name) VALUES (?1, ?2)"),
            params![migration.version, migration.name],
        )?;
    }
    Ok(())
}

fn backup_database(source: &Path, destination: &Path) -> Result<()> {
    if !source.is_file() {
        return Err(FeatureStorageError::InvalidSnapshot(format!(
            "Feature database `{}` is missing",
            source.display()
        )));
    }
    let source = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    source.busy_timeout(BUSY_TIMEOUT)?;
    verify_database(&source)?;
    let mut destination = Connection::open(destination)?;
    Backup::new(&source, &mut destination)?.run_to_completion(
        128,
        Duration::from_millis(2),
        None,
    )?;
    verify_database(&destination)?;
    Ok(())
}

fn verify_database(connection: &Connection) -> Result<()> {
    let integrity: String = connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        return Err(FeatureStorageError::InvalidSnapshot(format!(
            "SQLite integrity_check failed: {integrity}"
        )));
    }
    let mut foreign_keys = connection.prepare("PRAGMA foreign_key_check")?;
    if foreign_keys.query([])?.next()?.is_some() {
        return Err(FeatureStorageError::InvalidSnapshot(
            "SQLite foreign_key_check reported a violation".to_string(),
        ));
    }
    Ok(())
}

fn list_feature_databases(feature_dir: &Path) -> Result<Vec<String>> {
    if !feature_dir.exists() {
        return Ok(Vec::new());
    }
    let mut feature_ids = Vec::new();
    for entry in fs::read_dir(feature_dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("sqlite") {
            continue;
        }
        let feature_id = path
            .file_stem()
            .and_then(|value| value.to_str())
            .ok_or_else(|| {
                FeatureStorageError::InvalidSnapshot(format!(
                    "Feature database filename `{}` is not UTF-8",
                    path.display()
                ))
            })?;
        validate_identifier("Feature", feature_id)?;
        feature_ids.push(feature_id.to_string());
    }
    feature_ids.sort();
    Ok(feature_ids)
}

fn snapshot_manifest(scope_id: &str, feature_ids: &[String]) -> String {
    let mut manifest = format!("format={SNAPSHOT_FORMAT}\nworkspace={scope_id}\n");
    for feature_id in feature_ids {
        manifest.push_str("feature=");
        manifest.push_str(feature_id);
        manifest.push('\n');
    }
    manifest
}

fn read_snapshot_manifest(snapshot: &Path, expected_workspace: &str) -> Result<Vec<String>> {
    let manifest = fs::read_to_string(snapshot.join(SNAPSHOT_MANIFEST)).map_err(|error| {
        FeatureStorageError::InvalidSnapshot(format!("cannot read manifest: {error}"))
    })?;
    let mut format = None;
    let mut workspace = None;
    let mut feature_ids = Vec::new();
    for line in manifest.lines() {
        if let Some(value) = line.strip_prefix("format=") {
            format = Some(value);
        } else if let Some(value) = line.strip_prefix("workspace=") {
            workspace = Some(value);
        } else if let Some(value) = line.strip_prefix("feature=") {
            validate_identifier("Feature", value)?;
            feature_ids.push(value.to_string());
        } else {
            return Err(FeatureStorageError::InvalidSnapshot(format!(
                "unknown manifest entry `{line}`"
            )));
        }
    }
    if format != Some(SNAPSHOT_FORMAT) {
        return Err(FeatureStorageError::InvalidSnapshot(
            "unsupported snapshot format".to_string(),
        ));
    }
    if workspace != Some(expected_workspace) {
        return Err(FeatureStorageError::InvalidSnapshot(format!(
            "snapshot storage scope `{}` does not match `{expected_workspace}`",
            workspace.unwrap_or("<missing>")
        )));
    }
    feature_ids.sort();
    if feature_ids.windows(2).any(|ids| ids[0] == ids[1]) {
        return Err(FeatureStorageError::InvalidSnapshot(
            "duplicate Feature entry".to_string(),
        ));
    }
    for feature_id in &feature_ids {
        let database = snapshot
            .join("features")
            .join(format!("{feature_id}.sqlite"));
        if !database.is_file() {
            return Err(FeatureStorageError::InvalidSnapshot(format!(
                "Feature database `{}` is missing",
                database.display()
            )));
        }
    }
    Ok(feature_ids)
}

fn temporary_sibling(destination: &Path, operation: &str) -> Result<PathBuf> {
    let parent = destination.parent().ok_or_else(|| {
        FeatureStorageError::Operation(format!(
            "destination `{}` has no parent",
            destination.display()
        ))
    })?;
    let name = destination
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| {
            FeatureStorageError::Operation(format!(
                "destination `{}` has no UTF-8 filename",
                destination.display()
            ))
        })?;
    Ok(parent.join(format!(".{name}.{operation}-{}", Uuid::now_v7())))
}

#[cfg(test)]
mod identity_tests;

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};
    use std::thread;

    use rusqlite::OptionalExtension;

    use super::*;

    #[derive(Debug)]
    enum TestDomainError {
        Storage,
        Rejected,
    }

    impl From<FeatureStorageError> for TestDomainError {
        fn from(_error: FeatureStorageError) -> Self {
            Self::Storage
        }
    }

    fn create_items(transaction: &Transaction<'_>) -> Result<()> {
        transaction.execute_batch(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, value TEXT NOT NULL UNIQUE);",
        )?;
        Ok(())
    }

    fn add_audit(transaction: &Transaction<'_>) -> Result<()> {
        transaction.execute_batch(
            "CREATE TABLE audit (id INTEGER PRIMARY KEY, item_id INTEGER NOT NULL, note TEXT NOT NULL);",
        )?;
        Ok(())
    }

    const MIGRATIONS: &[FeatureMigration] = &[
        FeatureMigration::new(1, "create items", create_items),
        FeatureMigration::new(2, "add audit", add_audit),
    ];

    fn failing_migration(transaction: &Transaction<'_>) -> Result<()> {
        transaction.execute_batch("CREATE TABLE partial (id INTEGER PRIMARY KEY);")?;
        Err(FeatureStorageError::operation(
            "intentional migration failure",
        ))
    }

    const FAILING_MIGRATIONS: &[FeatureMigration] = &[
        FeatureMigration::new(1, "create items", create_items),
        FeatureMigration::new(2, "fail", failing_migration),
    ];

    fn registration(feature_id: &'static str) -> FeatureRegistration {
        FeatureRegistration::new(feature_id, MIGRATIONS)
    }

    fn add_canonical(transaction: &Transaction<'_>) -> Result<()> {
        transaction.execute_batch("CREATE TABLE canonical (id INTEGER PRIMARY KEY);")?;
        Ok(())
    }

    const GAPPED_MIGRATIONS: &[FeatureMigration] = &[
        MIGRATIONS[0],
        MIGRATIONS[1],
        FeatureMigration::new(5, "canonical", add_canonical),
    ];

    fn accept_published_history(_: &Transaction<'_>, applied: &[(u32, String)]) -> Result<()> {
        let expected = [
            (1, "create items"),
            (2, "add audit"),
            (3, "legacy three"),
            (4, "legacy four"),
            (5, "canonical"),
        ];
        if applied.len() <= expected.len()
            && applied
                .iter()
                .zip(expected)
                .all(|((version, name), (v, n))| *version == v && name == n)
        {
            Ok(())
        } else {
            Err(FeatureStorageError::operation("unknown published history"))
        }
    }

    fn accept_any_history(_: &Transaction<'_>, _: &[(u32, String)]) -> Result<()> {
        Ok(())
    }

    fn receipts(connection: &Connection) -> Result<Vec<(u32, String, String)>> {
        Ok(connection
            .prepare(&format!(
                "SELECT version, name, applied_at FROM {MIGRATION_TABLE} ORDER BY version"
            ))?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<std::result::Result<_, _>>()?)
    }

    fn seed_published_history(root: &Path) -> Vec<(u32, String, String)> {
        let manager = FeatureStorage::new(root);
        let registered = manager.register(registration("test-feature")).unwrap();
        let database = manager
            .scope("workspace")
            .unwrap()
            .open(&registered)
            .unwrap();
        database
            .transaction(|tx| {
                tx.execute_batch(&format!(
                    "INSERT INTO {MIGRATION_TABLE} (version, name) VALUES
                     (3, 'legacy three'), (4, 'legacy four');
                     UPDATE {MIGRATION_TABLE} SET applied_at = '2001-02-03 04:05:06';"
                ))?;
                Ok(())
            })
            .unwrap();
        let saved = database.with_connection(receipts).unwrap();
        manager.shutdown().unwrap();
        saved
    }

    #[test]
    fn custom_history_applies_above_saved_max_once_and_preserves_receipts_on_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let saved = seed_published_history(temp.path());
        let mut migrated = None;
        for _ in 0..2 {
            let manager = FeatureStorage::new(temp.path());
            let registered = manager
                .register(
                    FeatureRegistration::new("test-feature", GAPPED_MIGRATIONS)
                        .with_history_validation(accept_published_history),
                )
                .unwrap();
            let database = manager
                .scope("workspace")
                .unwrap()
                .open(&registered)
                .unwrap();
            assert_eq!(database.schema_version().unwrap(), 5);
            let current = database.with_connection(receipts).unwrap();
            assert_eq!(&current[..4], saved.as_slice());
            assert_eq!(current.len(), 5);
            assert_eq!((current[4].0, current[4].1.as_str()), (5, "canonical"));
            if let Some(previous) = &migrated {
                assert_eq!(&current, previous);
            }
            migrated = Some(current);
            manager.shutdown().unwrap();
        }
    }

    #[test]
    fn custom_history_does_not_backfill_missing_registered_versions() {
        let temp = tempfile::tempdir().unwrap();
        seed_published_history(temp.path());
        let path = temp.path().join("workspace/features/test-feature.sqlite");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                &format!("DELETE FROM {MIGRATION_TABLE} WHERE version = 2"),
                [],
            )
            .unwrap();
        let saved = receipts(&connection).unwrap();
        drop(connection);
        let manager = FeatureStorage::new(temp.path());
        let registered = manager
            .register(
                FeatureRegistration::new("test-feature", GAPPED_MIGRATIONS)
                    .with_history_validation(accept_any_history),
            )
            .unwrap();
        let database = manager
            .scope("workspace")
            .unwrap()
            .open(&registered)
            .unwrap();
        let current = database.with_connection(receipts).unwrap();
        assert_eq!(&current[..3], saved.as_slice());
        assert_eq!(
            current.iter().map(|row| row.0).collect::<Vec<_>>(),
            [1, 3, 4, 5]
        );
    }

    #[test]
    fn custom_history_plan_requires_nonzero_increasing_versions() {
        const ZERO: &[FeatureMigration] = &[FeatureMigration::new(0, "zero", create_items)];
        const DUPLICATE: &[FeatureMigration] = &[MIGRATIONS[0], MIGRATIONS[0]];
        const UNORDERED: &[FeatureMigration] = &[MIGRATIONS[1], MIGRATIONS[0]];
        const EMPTY_NAME: &[FeatureMigration] = &[FeatureMigration::new(5, " ", create_items)];
        for plan in [ZERO, DUPLICATE, UNORDERED, EMPTY_NAME] {
            let temp = tempfile::tempdir().unwrap();
            let manager = FeatureStorage::new(temp.path());
            assert!(matches!(
                manager.register(
                    FeatureRegistration::new("test-feature", plan)
                        .with_history_validation(accept_any_history)
                ),
                Err(FeatureStorageError::InvalidMigrationPlan { .. })
            ));
        }
        let temp = tempfile::tempdir().unwrap();
        let manager = FeatureStorage::new(temp.path());
        for plan in [GAPPED_MIGRATIONS, &GAPPED_MIGRATIONS[2..]] {
            assert!(matches!(
                manager.register(FeatureRegistration::new("test-feature", plan)),
                Err(FeatureStorageError::InvalidMigrationPlan { .. })
            ));
        }
        // Custom plans need not start at 1; an empty history applies the whole plan.
        let registered = manager
            .register(
                FeatureRegistration::new("test-feature", &GAPPED_MIGRATIONS[2..])
                    .with_history_validation(accept_any_history),
            )
            .unwrap();
        let database = manager
            .scope("workspace")
            .unwrap()
            .open(&registered)
            .unwrap();
        assert_eq!(database.schema_version().unwrap(), 5);
    }

    #[test]
    fn custom_history_rejects_unknown_receipts_and_registered_name_mismatches() {
        for (version, validator) in [
            (3, accept_published_history as FeatureHistoryValidation),
            (1, accept_any_history as FeatureHistoryValidation),
        ] {
            let temp = tempfile::tempdir().unwrap();
            seed_published_history(temp.path());
            let path = temp.path().join("workspace/features/test-feature.sqlite");
            let connection = Connection::open(&path).unwrap();
            connection
                .execute(
                    &format!("UPDATE {MIGRATION_TABLE} SET name = 'unknown' WHERE version = ?1"),
                    [version],
                )
                .unwrap();
            let saved = receipts(&connection).unwrap();
            let manager = FeatureStorage::new(temp.path());
            let registered = manager
                .register(
                    FeatureRegistration::new("test-feature", GAPPED_MIGRATIONS)
                        .with_history_validation(validator),
                )
                .unwrap();
            let result = manager.scope("workspace").unwrap().open(&registered);
            if version == 1 {
                assert!(matches!(
                    result,
                    Err(FeatureStorageError::MigrationHistory { .. })
                ));
            } else {
                assert!(
                    matches!(result, Err(FeatureStorageError::Operation(ref message))
                    if message == "unknown published history")
                );
            }
            assert_eq!(receipts(&connection).unwrap(), saved);
            assert_eq!(
                connection
                    .query_row(
                        "SELECT COUNT(*) FROM sqlite_schema WHERE name = 'canonical'",
                        [],
                        |row| row.get::<_, u32>(0),
                    )
                    .unwrap(),
                0
            );
        }
    }

    #[test]
    fn custom_history_migration_failure_rolls_back_pending_schema_and_receipts() {
        const PLAN: &[FeatureMigration] = &[
            GAPPED_MIGRATIONS[0],
            GAPPED_MIGRATIONS[1],
            GAPPED_MIGRATIONS[2],
            FeatureMigration::new(6, "fail", failing_migration),
        ];
        let temp = tempfile::tempdir().unwrap();
        let saved = seed_published_history(temp.path());
        let manager = FeatureStorage::new(temp.path());
        let registered = manager
            .register(
                FeatureRegistration::new("test-feature", PLAN)
                    .with_history_validation(accept_published_history),
            )
            .unwrap();
        for _ in 0..2 {
            assert!(matches!(
                manager.scope("workspace").unwrap().open(&registered),
                Err(FeatureStorageError::MigrationFailed { version: 6, .. })
            ));
            let connection =
                Connection::open(temp.path().join("workspace/features/test-feature.sqlite"))
                    .unwrap();
            assert_eq!(receipts(&connection).unwrap(), saved);
            assert_eq!(
                connection
                    .query_row(
                        "SELECT COUNT(*) FROM sqlite_schema WHERE name IN ('canonical', 'partial')",
                        [],
                        |row| row.get::<_, u32>(0),
                    )
                    .unwrap(),
                0
            );
        }
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn lifecycle_observation_is_manager_local_and_counts_retained_feature_operations() {
        use std::os::unix::fs::MetadataExt;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("storage");
        let manager = FeatureStorage::new(&root);
        let observer = manager.clone();
        // Even managers sharing a physical root must not share observation state.
        let other = FeatureStorage::new(&root);
        let feature = manager.register(registration("test-feature")).unwrap();
        let database = manager.scope("workspace").unwrap().open(&feature).unwrap();
        assert_eq!(
            other.lifecycle_observation(),
            LifecycleObservation::default()
        );
        let other_feature = other.register(registration("test-feature")).unwrap();
        let other_database = other
            .scope("workspace")
            .unwrap()
            .open(&other_feature)
            .unwrap();
        assert_eq!(database.identity(), other_database.identity());
        let identity = database.identity().clone();
        let lock_path = root.join(".lifecycle/workspace.lock");
        let lock_inode = fs::metadata(&lock_path).unwrap().ino();
        let other_before = other.lifecycle_observation();
        let opens_before = feature.open_observation();
        let before = observer.lifecycle_observation();

        database
            .with_connection(|connection| {
                let synchronous: u32 =
                    connection.query_row("PRAGMA synchronous", [], |row| row.get(0))?;
                assert_eq!(synchronous, 2, "durability policy remains FULL");
                Ok(())
            })
            .unwrap();
        let after_read = observer.lifecycle_observation();
        let read = after_read.since(before);
        assert_eq!(read.acquisitions, 1);
        assert_eq!(
            read.sync_attempts, 0,
            "same durable lifecycle needs no re-sync"
        );
        assert_eq!(read.lock_attempts, 1);
        assert_eq!(read.sync_nanoseconds, 0);
        assert!(read.lock_nanoseconds > 0);
        assert_eq!((read.failed_syncs, read.failed_locks), (0, 0));

        insert(&database.clone(), "observed commit").unwrap();
        let after_write = observer.lifecycle_observation();
        let write = after_write.since(after_read);
        assert_eq!(write.acquisitions, 1);
        assert_eq!(write.sync_attempts, 0);
        assert_eq!(write.lock_attempts, 1);
        assert_eq!(write.sync_nanoseconds, 0);
        assert!(write.lock_nanoseconds > 0);
        assert_eq!((write.failed_syncs, write.failed_locks), (0, 0));
        assert_eq!(after_write, manager.lifecycle_observation());
        assert_eq!(other_before, other.lifecycle_observation());
        assert_eq!(opens_before, feature.open_observation());
        assert_eq!(database.identity(), &identity);
        assert_eq!(fs::metadata(&lock_path).unwrap().ino(), lock_inode);
        // Re-read committed data through the independent manager's verified DB.
        assert_eq!(values(&other_database).unwrap(), ["observed commit"]);
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn lifecycle_observation_includes_retained_host_catalog_operations() {
        let temp = tempfile::tempdir().unwrap();
        let manager = FeatureStorage::new(temp.path().join("storage"));
        let database = manager
            .open_host_catalog::<FeatureStorageError>(
                &temp.path().join("host.sqlite"),
                "host-provision",
                "isolated test Host",
                |connection| {
                    connection.execute_batch(
                        "CREATE TABLE items (id INTEGER PRIMARY KEY, value TEXT NOT NULL UNIQUE);",
                    )?;
                    Ok(())
                },
            )
            .unwrap();
        let before = manager.lifecycle_observation();
        assert_eq!(before.acquisitions, 1);
        assert_eq!(before.sync_attempts, 1);
        assert_eq!(before.lock_attempts, 1);
        let identity = database.identity().clone();
        insert(&database, "host commit").unwrap();
        assert_eq!(values(&database).unwrap(), ["host commit"]);
        let delta = manager.lifecycle_observation().since(before);
        assert_eq!(delta.acquisitions, 2);
        assert_eq!(delta.sync_attempts, 0);
        assert_eq!(delta.lock_attempts, 2);
        assert_eq!(delta.sync_nanoseconds, 0);
        assert!(delta.lock_nanoseconds > 0);
        assert_eq!((delta.failed_syncs, delta.failed_locks), (0, 0));
        assert_eq!(database.identity(), &identity);
    }

    #[cfg(feature = "test-support")]
    #[test]
    fn lifecycle_observation_counts_failed_directory_attempts_without_suppressing_retry() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("storage");
        fs::create_dir(&root).unwrap();
        let obstacle = root.join(".lifecycle");
        fs::write(&obstacle, b"not a directory").unwrap();
        let manager = FeatureStorage::new(&root);
        let feature = manager.register(registration("test-feature")).unwrap();
        let scoped = manager.scope("workspace").unwrap();
        for _ in 0..2 {
            assert!(matches!(
                scoped.open(&feature),
                Err(FeatureStorageError::Io(_))
            ));
        }
        let failed = manager.lifecycle_observation();
        assert_eq!(failed.acquisitions, 2);
        assert_eq!(failed.sync_attempts, 2);
        assert_eq!(failed.failed_syncs, 2);
        assert!(failed.sync_nanoseconds > 0);
        assert_eq!(failed.lock_attempts, 0);
        assert_eq!(failed.lock_nanoseconds, 0);
        assert_eq!(failed.failed_locks, 0);
        assert_eq!(feature.open_observation(), OpenObservation::default());
        assert!(!root.join("workspace/features/test-feature.sqlite").exists());

        fs::remove_file(obstacle).unwrap();
        let database = scoped.open(&feature).unwrap();
        insert(&database, "retry committed").unwrap();
        assert_eq!(values(&database).unwrap(), ["retry committed"]);
        let retried = manager.lifecycle_observation().since(failed);
        assert!(retried.acquisitions > 0);
        assert_eq!(retried.sync_attempts, 1);
        assert_eq!(retried.lock_attempts, retried.acquisitions);
        assert_eq!((retried.failed_syncs, retried.failed_locks), (0, 0));
    }

    #[test]
    fn metadata_ancestor_links_are_synced_before_sqlite_initialization() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("server/feature-storage");
        let manager = FeatureStorage::new(&root);
        let registration = manager.register(registration("test-feature")).unwrap();
        let directory = root.join("workspace/features");
        let database_path = directory.join("test-feature.sqlite");
        let mut observed = Vec::new();
        let database = manager
            .open_with_directory_sync("workspace", &registration, |path| {
                assert!(
                    !database_path.exists(),
                    "SQLite must not start before directory durability"
                );
                assert!(path.is_dir());
                observed.push(path.to_path_buf());
                sync_directory(path)
            })
            .unwrap();
        for ancestor in directory.ancestors() {
            assert!(
                observed.iter().any(|path| path == ancestor),
                "missing parent-link sync: {}",
                ancestor.display()
            );
        }
        assert_eq!(database.schema_version().unwrap(), 2);
        insert(&database, "acknowledged").unwrap();
        assert_eq!(values(&database).unwrap(), vec!["acknowledged"]);
    }

    #[test]
    fn metadata_directory_sync_failure_rejects_admission_and_retry_resyncs_existing_links() {
        for (fail_component, after_catalog) in [
            ("server", false),
            ("server/feature-storage", false),
            ("server/feature-storage/workspace", false),
            ("server/feature-storage/workspace/features", false),
            ("server/feature-storage", true),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("server/feature-storage");
            let manager = FeatureStorage::new(&root);
            let registration = manager.register(registration("test-feature")).unwrap();
            let directory = root.join("workspace/features");
            let database_path = directory.join("test-feature.sqlite");
            let fail_at = temp.path().join(fail_component);
            let catalog = root.join(".owner.sqlite");
            let result = manager.open_with_directory_sync("workspace", &registration, |path| {
                if path == fail_at && catalog.exists() == after_catalog {
                    return Err(std::io::Error::other("injected directory flush failure"));
                }
                sync_directory(path)
            });
            assert!(matches!(result, Err(FeatureStorageError::Io(_))));
            assert!(
                directory.is_dir(),
                "failure leaves created directories to retry"
            );
            assert!(
                !database_path.exists(),
                "failure must precede SQLite initialization"
            );
            assert!(manager.lock_state().unwrap().connections.is_empty());
            if after_catalog {
                let owner = Connection::open_with_flags(&catalog, OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .unwrap();
                let requests: i64 = owner
                    .query_row("SELECT COUNT(*) FROM storage_requests", [], |row| {
                        row.get(0)
                    })
                    .unwrap();
                assert_eq!(requests, 0, "failed flush must not bind the Feature");
            }
            let mut resynced = HashSet::new();
            let database = manager
                .open_with_directory_sync("workspace", &registration, |path| {
                    resynced.insert(path.to_path_buf());
                    sync_directory(path)
                })
                .unwrap();
            for ancestor in directory.ancestors() {
                assert!(
                    resynced.contains(ancestor),
                    "retry omitted existing link: {}",
                    ancestor.display()
                );
            }
            insert(&database, "retry committed").unwrap();
            drop(database);
            let reopened = FeatureStorage::new(&root);
            let registered = reopened
                .register(FeatureRegistration::new("test-feature", MIGRATIONS))
                .unwrap();
            let database = reopened
                .scope("workspace")
                .unwrap()
                .open(&registered)
                .unwrap();
            assert_eq!(values(&database).unwrap(), vec!["retry committed"]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn metadata_host_symlink_paths_sync_configured_and_resolved_parent_links() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("separate-target/nested");
        fs::create_dir_all(&target).unwrap();
        let alias = temp.path().join("configured-alias");
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        let directory = alias.join("feature-storage/workspace/features");
        let mut observed = HashSet::new();
        durable_create_directory(&directory, &mut |path| {
            observed.insert(path.to_path_buf());
            sync_directory(path)
        })
        .unwrap();
        for ancestor in directory
            .ancestors()
            .chain(fs::canonicalize(&directory).unwrap().ancestors())
        {
            assert!(
                observed.contains(ancestor),
                "missing configured/target link: {}",
                ancestor.display()
            );
        }
    }

    #[test]
    fn reusable_connection_policy_and_manager_require_durable_commits() {
        let temp = tempfile::tempdir().unwrap();
        let verify = |connection: &Connection| {
            let integer = |pragma: &str| {
                connection
                    .query_row(pragma, [], |row| row.get::<_, u32>(0))
                    .unwrap()
            };
            assert_eq!(integer("PRAGMA busy_timeout"), 5_000);
            assert_eq!(integer("PRAGMA foreign_keys"), 1);
            assert_eq!(integer("PRAGMA synchronous"), 2); // FULL
            assert_eq!(
                connection
                    .query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))
                    .unwrap(),
                "wal"
            );
        };
        let connection = Connection::open(temp.path().join("job.sqlite")).unwrap();
        configure_connection(&connection).unwrap();
        verify(&connection);
        let manager = FeatureStorage::new(temp.path().join("features"));
        let registration = manager.register(registration("test-feature")).unwrap();
        let database = manager
            .scope("random-local-scope")
            .unwrap()
            .open(&registration)
            .unwrap();
        database
            .with_connection(|connection| {
                verify(connection);
                Ok(())
            })
            .unwrap();
    }

    fn insert(database: &FeatureDatabase, value: &str) -> Result<()> {
        database.transaction(|transaction| {
            transaction.execute("INSERT INTO items (value) VALUES (?1)", [value])?;
            Ok(())
        })
    }

    fn values(database: &FeatureDatabase) -> Result<Vec<String>> {
        database.with_connection(|connection| {
            let mut statement = connection.prepare("SELECT value FROM items ORDER BY id")?;
            statement
                .query_map([], |row| row.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Into::into)
        })
    }

    #[test]
    fn open_migrate_transaction_rollback_and_reopen_persist() {
        let temp = tempfile::tempdir().unwrap();
        let manager = FeatureStorage::new(temp.path().join("storage"));
        let workspace = manager.workspace("workspace-a").unwrap();
        let feature = workspace.register(registration("subject-memory")).unwrap();
        let database = workspace.open(&feature).unwrap();
        assert_eq!(database.schema_version().unwrap(), 2);
        insert(&database, "committed").unwrap();
        let error = database
            .transaction::<()>(|transaction| {
                transaction.execute("INSERT INTO items (value) VALUES ('rolled-back')", [])?;
                Err(FeatureStorageError::operation("reject candidate"))
            })
            .unwrap_err();
        assert!(error.to_string().contains("reject candidate"));
        assert_eq!(values(&database).unwrap(), ["committed"]);

        manager.shutdown().unwrap();
        assert!(matches!(
            values(&database).unwrap_err(),
            FeatureStorageError::DatabaseClosed
        ));

        let reopened = FeatureStorage::new(temp.path().join("storage"));
        let workspace = reopened.workspace("workspace-a").unwrap();
        let feature = workspace.register(registration("subject-memory")).unwrap();
        let database = workspace.open(&feature).unwrap();
        assert_eq!(values(&database).unwrap(), ["committed"]);
        assert_eq!(database.schema_version().unwrap(), 2);
    }

    #[test]
    fn typed_domain_error_rolls_back_transaction() {
        let temp = tempfile::tempdir().unwrap();
        let manager = FeatureStorage::new(temp.path().join("storage"));
        let workspace = manager.workspace("workspace-a").unwrap();
        let feature = workspace.register(registration("feature-a")).unwrap();
        let database = workspace.open(&feature).unwrap();

        let result = database.try_transaction::<(), TestDomainError>(|transaction| {
            transaction
                .execute("INSERT INTO items (value) VALUES ('must-roll-back')", [])
                .map_err(FeatureStorageError::from)?;
            Err(TestDomainError::Rejected)
        });
        assert!(matches!(result, Err(TestDomainError::Rejected)));
        assert!(values(&database).unwrap().is_empty());
    }

    #[test]
    fn workspace_and_feature_databases_are_isolated() {
        let temp = tempfile::tempdir().unwrap();
        let manager = FeatureStorage::new(temp.path().join("storage"));
        let feature_a = manager.register(registration("feature-a")).unwrap();
        let feature_b = manager.register(registration("feature-b")).unwrap();
        let workspace_a = manager.workspace("workspace-a").unwrap();
        let workspace_b = manager.workspace("workspace-b").unwrap();
        let a_a = workspace_a.open(&feature_a).unwrap();
        let a_b = workspace_a.open(&feature_b).unwrap();
        let b_a = workspace_b.open(&feature_a).unwrap();
        insert(&a_a, "workspace-a/feature-a").unwrap();
        insert(&a_b, "workspace-a/feature-b").unwrap();
        insert(&b_a, "workspace-b/feature-a").unwrap();
        assert_eq!(values(&a_a).unwrap(), ["workspace-a/feature-a"]);
        assert_eq!(values(&a_b).unwrap(), ["workspace-a/feature-b"]);
        assert_eq!(values(&b_a).unwrap(), ["workspace-b/feature-a"]);
        assert_eq!(a_a.schema_version().unwrap(), 2);
        assert_eq!(a_b.schema_version().unwrap(), 2);
        assert_eq!(b_a.schema_version().unwrap(), 2);
    }

    #[test]
    fn concurrent_open_migrates_once_and_reuses_connection() {
        let temp = tempfile::tempdir().unwrap();
        let manager = FeatureStorage::new(temp.path().join("storage"));
        let workspace = manager.workspace("workspace-a").unwrap();
        let feature = workspace.register(registration("feature-a")).unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let threads = (0..2)
            .map(|_| {
                let workspace = workspace.clone();
                let feature = feature.clone();
                let barrier = barrier.clone();
                thread::spawn(move || {
                    barrier.wait();
                    workspace.open(&feature).unwrap()
                })
            })
            .collect::<Vec<_>>();
        barrier.wait();
        let mut databases = Vec::new();
        for thread in threads {
            databases.push(thread.join().unwrap());
        }
        assert!(Arc::ptr_eq(&databases[0].inner, &databases[1].inner));
        assert_eq!(databases[0].schema_version().unwrap(), 2);
    }

    #[test]
    fn independent_managers_serialize_migration_and_writes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("storage");
        let first_manager = FeatureStorage::new(&root);
        let second_manager = FeatureStorage::new(&root);
        let barrier = Arc::new(Barrier::new(3));
        let open = |manager: FeatureStorage, barrier: Arc<Barrier>| {
            thread::spawn(move || {
                let workspace = manager.workspace("workspace-a").unwrap();
                let feature = workspace.register(registration("feature-a")).unwrap();
                barrier.wait();
                let database = workspace.open(&feature).unwrap();
                (manager, database)
            })
        };
        let first = open(first_manager, barrier.clone());
        let second = open(second_manager, barrier.clone());
        barrier.wait();
        let (first_manager, first_database) = first.join().unwrap();
        let (second_manager, second_database) = second.join().unwrap();
        assert_eq!(first_database.schema_version().unwrap(), 2);
        assert_eq!(second_database.schema_version().unwrap(), 2);

        let writers = (0..16)
            .map(|index| {
                let database = if index % 2 == 0 {
                    first_database.clone()
                } else {
                    second_database.clone()
                };
                thread::spawn(move || insert(&database, &format!("manager-value-{index}")))
            })
            .collect::<Vec<_>>();
        for writer in writers {
            writer.join().unwrap().unwrap();
        }
        assert_eq!(values(&first_database).unwrap().len(), 16);
        drop((first_manager, second_manager));
    }

    #[test]
    fn concurrent_writes_are_serialized_without_lost_updates() {
        let temp = tempfile::tempdir().unwrap();
        let manager = FeatureStorage::new(temp.path().join("storage"));
        let workspace = manager.workspace("workspace-a").unwrap();
        let feature = workspace.register(registration("feature-a")).unwrap();
        let database = workspace.open(&feature).unwrap();
        let threads = (0..8)
            .map(|index| {
                let database = database.clone();
                thread::spawn(move || insert(&database, &format!("value-{index}")))
            })
            .collect::<Vec<_>>();
        for thread in threads {
            thread.join().unwrap().unwrap();
        }
        assert_eq!(values(&database).unwrap().len(), 8);
    }

    #[test]
    fn failed_migration_rolls_back_schema_and_version() {
        let temp = tempfile::tempdir().unwrap();
        let manager = FeatureStorage::new(temp.path().join("storage"));
        let workspace = manager.workspace("workspace-a").unwrap();
        let feature = workspace
            .register(FeatureRegistration::new("broken", FAILING_MIGRATIONS))
            .unwrap();
        let error = workspace.open(&feature).err().unwrap();
        assert!(matches!(error, FeatureStorageError::MigrationFailed { .. }));
        let path = temp
            .path()
            .join("storage/workspace-a/features/broken.sqlite");
        let connection = Connection::open(path).unwrap();
        let migration_table_exists: bool = connection
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [MIGRATION_TABLE],
                |_| Ok(true),
            )
            .optional()
            .unwrap()
            .unwrap_or(false);
        assert!(!migration_table_exists);
        let partial_exists: bool = connection
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'partial'",
                [],
                |_| Ok(true),
            )
            .optional()
            .unwrap()
            .unwrap_or(false);
        assert!(!partial_exists);
    }

    #[test]
    fn rejects_invalid_identifiers_and_newer_schema() {
        let temp = tempfile::tempdir().unwrap();
        let manager = FeatureStorage::new(temp.path().join("storage"));
        assert!(manager.workspace("../escape").is_err());
        assert!(
            manager
                .register(FeatureRegistration::new("bad/name", MIGRATIONS))
                .is_err()
        );

        let workspace = manager.workspace("workspace-a").unwrap();
        let feature = workspace.register(registration("feature-a")).unwrap();
        let database = workspace.open(&feature).unwrap();
        database
            .with_connection(|connection| {
                connection.execute(
                    &format!("INSERT INTO {MIGRATION_TABLE} (version, name) VALUES (99, 'future')"),
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        drop(database);
        manager.shutdown().unwrap();

        let manager = FeatureStorage::new(temp.path().join("storage"));
        let workspace = manager.workspace("workspace-a").unwrap();
        let feature = workspace.register(registration("feature-a")).unwrap();
        assert!(matches!(
            workspace.open(&feature).err().unwrap(),
            FeatureStorageError::UnsupportedSchema { actual: 99, .. }
        ));
    }

    #[test]
    fn registration_is_lazy_and_disable_preserves_data() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("storage");
        let manager = FeatureStorage::new(&root);
        let workspace = manager.workspace("workspace-a").unwrap();
        let feature = workspace.register(registration("feature-a")).unwrap();
        assert!(!root.exists(), "registration must not create storage");
        let database = workspace.open(&feature).unwrap();
        insert(&database, "retained").unwrap();
        manager.shutdown().unwrap();

        let disabled = FeatureStorage::new(&root);
        assert!(root.join("workspace-a/features/feature-a.sqlite").is_file());
        disabled.shutdown().unwrap();

        let enabled = FeatureStorage::new(&root);
        let workspace = enabled.workspace("workspace-a").unwrap();
        let feature = workspace.register(registration("feature-a")).unwrap();
        assert_eq!(
            values(&workspace.open(&feature).unwrap()).unwrap(),
            ["retained"]
        );
    }

    #[test]
    fn backup_restore_is_consistent_and_includes_disabled_features() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("storage");
        let snapshot = temp.path().join("snapshot");
        let manager = FeatureStorage::new(&root);
        let workspace = manager.workspace("workspace-a").unwrap();
        let feature = workspace.register(registration("feature-a")).unwrap();
        let database = workspace.open(&feature).unwrap();
        insert(&database, "snapshot-value").unwrap();
        drop(database);
        drop(workspace);
        manager.shutdown().unwrap();
        // An unregistered/disabled Feature still belongs to its source owner.
        let manager = FeatureStorage::new(&root);
        let workspace = manager.workspace("workspace-a").unwrap();
        workspace.backup(&snapshot).unwrap();
        drop(workspace);
        manager.shutdown().unwrap();
        // Simulate lost data files, not an explicit erasure request. Owner receipts survive.
        fs::remove_dir_all(root.join("workspace-a")).unwrap();
        let manager = FeatureStorage::new(&root);
        let workspace = manager.workspace("workspace-a").unwrap();
        workspace.restore(&snapshot).unwrap();
        let feature = workspace.register(registration("feature-a")).unwrap();
        assert_eq!(
            values(&workspace.open(&feature).unwrap()).unwrap(),
            ["snapshot-value"]
        );
        workspace.delete().unwrap();
        assert!(matches!(
            workspace.restore(&snapshot),
            Err(FeatureStorageError::ScopeMaintenance(_))
        ));
        let fresh = FeatureStorage::new(temp.path().join("fresh-target"));
        assert!(matches!(
            fresh
                .scope("workspace-a")
                .unwrap()
                .restore_from(&snapshot, &workspace),
            Err(FeatureStorageError::ScopeMaintenance(_))
        ));
    }

    #[test]
    fn workspace_delete_closes_handles_and_is_target_limited() {
        let temp = tempfile::tempdir().unwrap();
        let manager = FeatureStorage::new(temp.path().join("storage"));
        let feature = manager.register(registration("feature-a")).unwrap();
        let workspace_a = manager.workspace("workspace-a").unwrap();
        let workspace_b = manager.workspace("workspace-b").unwrap();
        let database_a = workspace_a.open(&feature).unwrap();
        let database_b = workspace_b.open(&feature).unwrap();
        insert(&database_a, "a").unwrap();
        insert(&database_b, "b").unwrap();
        workspace_a.delete().unwrap();
        assert!(matches!(
            values(&database_a).unwrap_err(),
            FeatureStorageError::DatabaseClosed
        ));
        assert_eq!(values(&database_b).unwrap(), ["b"]);
        assert!(!temp.path().join("storage/workspace-a").exists());
        assert!(temp.path().join("storage/workspace-b").exists());
    }

    #[test]
    fn shutdown_waits_for_operation_and_rejects_later_use() {
        let temp = tempfile::tempdir().unwrap();
        let manager = FeatureStorage::new(temp.path().join("storage"));
        let workspace = manager.workspace("workspace-a").unwrap();
        let feature = workspace.register(registration("feature-a")).unwrap();
        let database = workspace.open(&feature).unwrap();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let operation = {
            let database = database.clone();
            let entered = entered.clone();
            let release = release.clone();
            thread::spawn(move || {
                database.with_connection(|_| {
                    entered.wait();
                    release.wait();
                    Ok(())
                })
            })
        };
        entered.wait();
        let shutdown = {
            let manager = manager.clone();
            thread::spawn(move || manager.shutdown())
        };
        while database.inner.accepting_operations.load(Ordering::Acquire) {
            thread::yield_now();
        }
        assert!(!shutdown.is_finished());
        assert!(matches!(
            values(&database).unwrap_err(),
            FeatureStorageError::DatabaseClosed
        ));
        release.wait();
        operation.join().unwrap().unwrap();
        shutdown.join().unwrap().unwrap();
        assert!(matches!(
            values(&database).unwrap_err(),
            FeatureStorageError::DatabaseClosed
        ));
        assert!(matches!(
            workspace.open(&feature).err().unwrap(),
            FeatureStorageError::ShuttingDown
        ));
    }
}

#[cfg(test)]
mod baseline_tests;
