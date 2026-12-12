//! Feature-owned durable identities for Internal SubWorkers.
//!
//! Construct one root per external storage and clone/derive views from it. The
//! shared mutex serializes reads, operation recording, publication and child-store
//! acquisition; independently opened roots are not a cross-process lock. An
//! unexpected disk replacement fails closed instead of overwriting another writer.
//!
//! Rows are operation/child evidence, not independent name reservations. The Host
//! owns live name admission; different operations may retain the same parent/name.
//! Only spawn configuration and lifecycle intent belong here. Session identity,
//! active Segment and manifest metadata belong exclusively to the child store.
//! Spawn preflight and reversible scope admission precede durable recording.
//! The operation row and creation fence must precede Worker/Session publication.

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use session_store::WorkerMetadata;
use session_store::external_storage::{FeatureChildStore, FeatureExternalStorage};
use uuid::Uuid;

const REGISTRY_VERSION: u32 = 3;

/// A retained identity, not a Session or a claim that a Worker is running.
///
/// `config` is the exact supplied JSON value, including the saved scope, cwd,
/// command grant and attachment identities. It is neither hashed nor logged by
/// this module. Callers must not put Session/Segment/manifest state in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChildRecord {
    pub(crate) id: Uuid,
    #[serde(deserialize_with = "required_option")]
    pub(crate) parent_id: Option<Uuid>,
    pub(crate) name: String,
    pub(crate) operation_id: String,
    pub(crate) config: Value,
    /// Private original review capability, never a spawn fingerprint or history.
    #[serde(deserialize_with = "required_option")]
    pub(crate) review_binding: Option<crate::worker::ReviewerContinuationBinding>,
    pub(crate) registered: bool,
    /// Allocation may have published child data. Missing/corrupt data after this
    /// fence is never an unused identity. Older rows lack that evidence, so
    /// conservatively treat them as already allocated, not safe to recreate.
    #[serde(default = "creation_may_have_started")]
    pub(crate) creation_started: bool,
    pub(crate) stop_requested: bool,
    #[serde(deserialize_with = "required_option")]
    pub(crate) last_error: Option<String>,
    pub(crate) initial_input_id: String,
    /// Opaque source cursor only, never a duplicated lifecycle notification body.
    #[serde(deserialize_with = "required_option")]
    pub(crate) last_notified_source: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    version: u32,
    rows: Vec<ChildRecord>,
}

/// A parent-limited view. There is intentionally no constructor taking a parent
/// UUID: only a known direct child can derive the next level of the tree.
#[derive(Clone)]
pub(crate) struct SubWorkerPersistence {
    storage: Arc<FeatureExternalStorage>,
    parent_id: Option<Uuid>,
    shared: Arc<Mutex<RegistryState>>,
    notifications: Arc<Mutex<()>>,
}

/// A qualified history reader, deliberately lacking every mutation/admission API.
/// Stopped ancestors still own their saved descendants; observation is not execution.
#[derive(Clone)]
pub(crate) struct RetainedSubWorkerView(SubWorkerPersistence);

impl RetainedSubWorkerView {
    pub(crate) fn rows(&self) -> io::Result<Vec<ChildRecord>> {
        let mut state = self.0.lock()?;
        state.refresh(self.0.storage.as_ref())?;
        if let Some(id) = self.0.parent_id {
            if !state.registry.rows.iter().any(|row| row.id == id) {
                return Err(invalid("retained SubWorker parent is missing"));
            }
        }
        Ok(state
            .registry
            .rows
            .iter()
            .filter(|row| row.parent_id == self.0.parent_id)
            .cloned()
            .collect())
    }

    pub(crate) fn row(&self, id: Uuid) -> io::Result<ChildRecord> {
        self.rows()?
            .into_iter()
            .find(|row| row.id == id)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unknown or non-direct retained SubWorker identity",
                )
            })
    }

    pub(crate) fn child(&self, id: Uuid) -> io::Result<Self> {
        self.row(id)?;
        let mut inner = self.0.clone();
        inner.parent_id = Some(id);
        Ok(Self(inner))
    }

    pub(crate) fn child_store(&self, id: Uuid) -> io::Result<FeatureChildStore> {
        let row = self.row(id)?;
        self.0
            .storage
            .child_store(row.id, &row.name, false)
            .map_err(io::Error::other)
    }
}

impl SubWorkerPersistence {
    pub(crate) fn retained_view(&self) -> RetainedSubWorkerView {
        RetainedSubWorkerView(self.clone())
    }

    pub(crate) fn root(storage: Arc<FeatureExternalStorage>) -> io::Result<Self> {
        storage.reconcile_registry_publication()?;
        let state = RegistryState::open(storage.as_ref())?;
        Ok(Self {
            storage,
            parent_id: None,
            shared: Arc::new(Mutex::new(state)),
            notifications: Arc::new(Mutex::new(())),
        })
    }

    pub(crate) fn child(&self, id: Uuid) -> io::Result<Self> {
        self.lock()?
            .check_child(self.storage.as_ref(), self.parent_id, id, true)?;
        Ok(Self {
            storage: self.storage.clone(),
            parent_id: Some(id),
            shared: self.shared.clone(),
            notifications: self.notifications.clone(),
        })
    }

    pub(crate) fn notification_guard(&self) -> io::Result<MutexGuard<'_, ()>> {
        self.notifications
            .lock()
            .map_err(|_| io::Error::other("SubWorker notification delivery lock poisoned"))
    }

    /// Includes stopped historical identities and same-name operation attempts.
    pub(crate) fn rows(&self) -> io::Result<Vec<ChildRecord>> {
        self.lock()?.rows(self.storage.as_ref(), self.parent_id)
    }

    /// Read a direct child's evidence by UUID, including its explicit stop intent.
    pub(crate) fn row(&self, id: Uuid) -> io::Result<ChildRecord> {
        self.lock()?
            .check_child(self.storage.as_ref(), self.parent_id, id, false)
    }

    /// Singleton convenience for tests, never a live name-admission decision.
    #[cfg(test)]
    pub(crate) fn get(&self, name: &str) -> io::Result<Option<ChildRecord>> {
        let mut matches = self
            .rows()?
            .into_iter()
            .filter(|row| row.name == name && !row.stop_requested);
        let row = matches.next();
        if matches.next().is_some() {
            return Err(invalid(
                "multiple non-stopped SubWorker rows match this name",
            ));
        }
        Ok(row)
    }

    /// Inspect exact spawn replay without publishing an operation row.
    pub(crate) fn find_operation(
        &self,
        operation_id: &str,
        name: &str,
        spawn_config: &Value,
    ) -> io::Result<Option<ChildRecord>> {
        validate_input(operation_id, name)?;
        let row = self
            .rows()?
            .into_iter()
            .find(|row| row.operation_id == operation_id);
        if let Some(row) = &row
            && (row.name != name || row.config != *spawn_config)
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "SubWorker operation key was used with different input",
            ));
        }
        Ok(row)
    }

    /// Idempotency is scoped to this parent and binds both name and exact JSON
    /// configuration. Different operation IDs may share a name without stopping
    /// earlier rows. Replay always returns the original identity, even if stopped.
    pub(crate) fn ensure_operation(
        &self,
        operation_id: &str,
        name: &str,
        spawn_config: Value,
    ) -> io::Result<ChildRecord> {
        self.mutate(Mutation::EnsureOperation {
            operation_id: operation_id.to_owned(),
            name: name.to_owned(),
            config: spawn_config,
        })
    }

    pub(crate) fn mark_creation_started(&self, id: Uuid) -> io::Result<()> {
        let mut state = self.lock()?;
        match state.mutate(
            self.storage.as_ref(),
            self.parent_id,
            Mutation::MarkCreationStarted(id),
        ) {
            Ok(_) => Ok(()),
            Err(error) => {
                // A rename may have succeeded before the directory sync failed.
                // Observe only our exact candidate before allowing Worker writes.
                // An unreadable/foreign outcome retains the pending fence.
                let candidate = state
                    .pending
                    .as_ref()
                    .filter(|pending| {
                        pending.parent_id == self.parent_id
                            && pending.mutation == Mutation::MarkCreationStarted(id)
                    })
                    .map(|pending| pending.result.clone());
                if let Some(candidate) = candidate
                    && state.refresh(self.storage.as_ref()).is_ok()
                    && state.pending.is_none()
                    && state.registry.direct_child(self.parent_id, id)? == &candidate
                {
                    Ok(())
                } else {
                    Err(error)
                }
            }
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn before_creation_publication(&self, hook: impl FnOnce() + Send + 'static) {
        self.lock().unwrap().before_creation_publication = Some(Box::new(hook));
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn after_registry_temp_sync(
        &self,
        hook: impl FnOnce(&std::path::Path) -> io::Result<()> + Send + 'static,
    ) -> io::Result<()> {
        self.storage.after_registry_temp_sync(hook)
    }

    pub(crate) fn bind_review(
        &self,
        id: Uuid,
        binding: crate::worker::ReviewerContinuationBinding,
    ) -> io::Result<()> {
        self.mutate(Mutation::BindReview { id, binding })
            .map(|_| ())
    }

    pub(crate) fn mark_registered(&self, id: Uuid) -> io::Result<()> {
        self.mutate(Mutation::MarkRegistered(id)).map(|_| ())
    }

    /// Retain explicit stop intent without deleting the operation/child evidence.
    /// The Host still owns stopping execution and reclaiming delegated resources.
    pub(crate) fn request_stop(&self, id: Uuid) -> io::Result<()> {
        self.mutate(Mutation::RequestStop(id)).map(|_| ())
    }

    pub(crate) fn record_error(&self, id: Uuid, error: Option<String>) -> io::Result<()> {
        self.mutate(Mutation::RecordError { id, error }).map(|_| ())
    }

    /// Save the last delivered lifecycle source, including for stopped rows.
    /// The caller must deliver and acknowledge in source order: source IDs are
    /// opaque, so this API cannot compare their order or prevent a stale ack.
    /// Repeating the current source is a no-op. On error retry the same source,
    /// rather than advancing past an uncertain publication.
    pub(crate) fn mark_notified(&self, id: Uuid, source_id: &str) -> io::Result<()> {
        self.mutate(Mutation::MarkNotified {
            id,
            source_id: source_id.to_owned(),
        })
        .map(|_| ())
    }

    /// Read existing saved manifest/active metadata without requiring a usable
    /// Session store. The UUID must name this view's direct known child, even
    /// when inspecting a stopped historical identity after its name was reused.
    /// Missing/corrupt child metadata stays an error; nothing is allocated.
    pub(crate) fn read_child_metadata(&self, id: Uuid) -> io::Result<WorkerMetadata> {
        let mut state = self.lock()?;
        let row = state.check_child(self.storage.as_ref(), self.parent_id, id, false)?;
        self.storage
            .read_child_metadata(row.id, &row.name)
            .map_err(io::Error::other)
    }

    /// Storage can only be obtained for a known direct child of this view.
    /// Existing stopped stores remain accessible by their original UUID, but
    /// cannot be created again. No display-name lookup can redirect an old ID.
    /// Storage errors retain their typed cause inside the I/O error. The Host
    /// wrapper retains the namespace writer and parent retention fences.
    pub(crate) fn child_store(&self, id: Uuid, create: bool) -> io::Result<FeatureChildStore> {
        let mut state = self.lock()?;
        let row = state.check_child(self.storage.as_ref(), self.parent_id, id, create)?;
        if create && (row.creation_started || row.registered) {
            return Err(invalid(
                "potentially published SubWorker store cannot be allocated again",
            ));
        }
        // Keep the shared lock through acquisition so stop cannot race validation.
        // This is a store handle, not fresh execution authority.
        self.storage
            .child_store(row.id, &row.name, create)
            .map_err(io::Error::other)
    }

    fn lock(&self) -> io::Result<MutexGuard<'_, RegistryState>> {
        self.shared
            .lock()
            .map_err(|_| io::Error::other("SubWorker registry mutex poisoned"))
    }

    fn mutate(&self, mutation: Mutation) -> io::Result<ChildRecord> {
        self.lock()?
            .mutate(self.storage.as_ref(), self.parent_id, mutation)
    }
}

// A small internal seam lets tests exercise the same registry state machine on
// real files without depending on the Host's external-storage constructor.
trait RegistryStorage {
    fn read_registry(&self) -> io::Result<Option<Vec<u8>>>;
    fn publish_registry(&self, bytes: &[u8]) -> io::Result<()>;
}

impl RegistryStorage for FeatureExternalStorage {
    fn read_registry(&self) -> io::Result<Option<Vec<u8>>> {
        FeatureExternalStorage::read_registry(self)
    }

    fn publish_registry(&self, bytes: &[u8]) -> io::Result<()> {
        FeatureExternalStorage::publish_registry(self, bytes)
    }
}

#[derive(Clone, PartialEq, Eq)]
enum Mutation {
    EnsureOperation {
        operation_id: String,
        name: String,
        config: Value,
    },
    BindReview {
        id: Uuid,
        binding: crate::worker::ReviewerContinuationBinding,
    },
    MarkCreationStarted(Uuid),
    MarkRegistered(Uuid),
    RequestStop(Uuid),
    RecordError {
        id: Uuid,
        error: Option<String>,
    },
    MarkNotified {
        id: Uuid,
        source_id: String,
    },
}

struct PendingPublication {
    parent_id: Option<Uuid>,
    mutation: Mutation,
    registry: Registry,
    bytes: Vec<u8>,
    result: ChildRecord,
}

struct RegistryState {
    registry: Registry,
    /// Exact bytes, not a reserialization: whitespace changes are not ours.
    bytes: Vec<u8>,
    /// An error can follow rename. Roll back the visible state but retain the
    /// exact candidate, operation and generated UUIDs until disk is reconciled.
    pending: Option<PendingPublication>,
    #[cfg(any(test, feature = "test-support"))]
    before_creation_publication: Option<Box<dyn FnOnce() + Send>>,
}

impl RegistryState {
    fn open(storage: &dyn RegistryStorage) -> io::Result<Self> {
        let (registry, bytes) = match storage.read_registry()? {
            Some(bytes) => {
                // The storage capability retains the exclusive namespace writer.
                // Migrate v1/v2 under that owner lock without changing saved
                // identities/config. Legacy v1 reviews have no saved capability.
                let value: Value = serde_json::from_slice(&bytes)
                    .map_err(|_| invalid("invalid SubWorker registry"))?;
                let version = value.get("version").and_then(Value::as_u64);
                if matches!(version, Some(1 | 2)) {
                    let mut migrated = value;
                    migrated["version"] = Value::from(REGISTRY_VERSION);
                    if version == Some(1) {
                        let rows = migrated
                            .get_mut("rows")
                            .and_then(Value::as_array_mut)
                            .ok_or_else(|| invalid("missing SubWorker rows"))?;
                        for row in rows {
                            let row = row
                                .as_object_mut()
                                .ok_or_else(|| invalid("invalid SubWorker row"))?;
                            if row.contains_key("review_binding") {
                                return Err(invalid(
                                    "unexpected private binding in legacy registry",
                                ));
                            }
                            row.insert("review_binding".into(), Value::Null);
                        }
                    }
                    let candidate = serde_json::to_vec(&migrated).map_err(io::Error::other)?;
                    let registry = decode(&candidate)?;
                    let candidate = encode(&registry)?;
                    storage.publish_registry(&candidate)?;
                    (registry, candidate)
                } else {
                    (decode(&bytes)?, bytes)
                }
            }
            None => {
                let registry = Registry {
                    version: REGISTRY_VERSION,
                    rows: Vec::new(),
                };
                let bytes = encode(&registry)?;
                // On failure root construction fails. A later open reads the
                // actual file; no child operation or side effect exists yet.
                storage.publish_registry(&bytes)?;
                (registry, bytes)
            }
        };
        Ok(Self {
            registry,
            bytes,
            pending: None,
            #[cfg(any(test, feature = "test-support"))]
            before_creation_publication: None,
        })
    }

    fn refresh(&mut self, storage: &dyn RegistryStorage) -> io::Result<()> {
        let bytes = storage
            .read_registry()?
            .ok_or_else(|| invalid("known SubWorker registry is missing"))?;
        if let Some(pending) = &self.pending {
            if bytes == pending.bytes {
                let pending = self
                    .pending
                    .take()
                    .expect("pending publication was observed");
                self.registry = pending.registry;
                self.bytes = pending.bytes;
                return Ok(());
            }
        }
        if bytes != self.bytes {
            // Even valid but unrecognized bytes cannot authorize a blind RMW.
            return Err(invalid(
                "SubWorker registry bytes changed outside this shared handle",
            ));
        }
        Ok(())
    }

    fn rows(
        &mut self,
        storage: &dyn RegistryStorage,
        parent_id: Option<Uuid>,
    ) -> io::Result<Vec<ChildRecord>> {
        self.refresh(storage)?;
        self.registry.check_parent(parent_id)?;
        Ok(self
            .registry
            .rows
            .iter()
            .filter(|row| row.parent_id == parent_id)
            .cloned()
            .collect())
    }

    fn check_child(
        &mut self,
        storage: &dyn RegistryStorage,
        parent_id: Option<Uuid>,
        id: Uuid,
        require_active: bool,
    ) -> io::Result<ChildRecord> {
        self.refresh(storage)?;
        self.registry.check_parent(parent_id)?;
        let row = self.registry.direct_child(parent_id, id)?;
        if require_active && row.stop_requested {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "SubWorker identity has explicit stop intent",
            ));
        }
        if require_active && self.pending.is_some() {
            // Do not create stores/delegate views while a publication outcome is
            // unresolved, even if the previous file was observed again.
            return Err(pending_error());
        }
        Ok(row.clone())
    }

    fn mutate(
        &mut self,
        storage: &dyn RegistryStorage,
        parent_id: Option<Uuid>,
        mutation: Mutation,
    ) -> io::Result<ChildRecord> {
        self.refresh(storage)?;
        self.registry.check_parent(parent_id)?;
        // The creation fence follows allocation, before any Worker publication.
        // If its failed publication is still on the exact old bytes, an exact
        // spawn replay may reuse that unused allocation instead of publishing the
        // fence early and making a scaffold look like a damaged known Session.
        // No other operation/configuration can abandon the pending mutation.
        let retry_unused = self.pending.as_ref().is_some_and(|pending| {
            let (
                Mutation::MarkCreationStarted(id),
                Mutation::EnsureOperation {
                    operation_id,
                    name,
                    config,
                },
            ) = (&pending.mutation, &mutation)
            else {
                return false;
            };
            pending.parent_id == parent_id
                && self.registry.direct_child(parent_id, *id).is_ok_and(|row| {
                    !row.creation_started
                        && !row.registered
                        && !row.stop_requested
                        && row.operation_id == *operation_id
                        && row.name == *name
                        && row.config == *config
                })
        });
        if retry_unused {
            self.pending = None;
        }
        if let Some(pending) = &self.pending {
            if pending.parent_id != parent_id || pending.mutation != mutation {
                return Err(pending_error());
            }
            // Disk still has the exact previous bytes. Retry only the original
            // operation and exact candidate, preserving IDs and secret-bearing
            // config without producing another key or child identity.
        } else {
            let mut registry = self.registry.clone();
            let (result, changed) = registry.apply(parent_id, &mutation)?;
            if !changed {
                return Ok(result);
            }
            registry.validate()?;
            let bytes = encode(&registry)?;
            self.pending = Some(PendingPublication {
                parent_id,
                mutation,
                registry,
                bytes,
                result,
            });
        }
        #[cfg(any(test, feature = "test-support"))]
        if matches!(
            self.pending.as_ref().unwrap().mutation,
            Mutation::MarkCreationStarted(_)
        ) && let Some(hook) = self.before_creation_publication.take()
        {
            // The hook changes the real filesystem; the production publisher
            // itself must report the error, after the allocator already ran.
            hook();
        }
        let pending = self.pending.as_ref().expect("publication candidate exists");
        // Failure leaves the old visible state AND the exact pending request.
        storage.publish_registry(&pending.bytes)?;
        let pending = self.pending.take().expect("publication candidate exists");
        self.registry = pending.registry;
        self.bytes = pending.bytes;
        Ok(pending.result)
    }
}

impl Registry {
    fn direct_child(&self, parent_id: Option<Uuid>, id: Uuid) -> io::Result<&ChildRecord> {
        self.rows
            .iter()
            .find(|row| row.id == id && row.parent_id == parent_id)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unknown or non-direct SubWorker identity",
                )
            })
    }

    fn check_parent(&self, mut parent_id: Option<Uuid>) -> io::Result<()> {
        // Recheck on every operation: a previously derived view cannot continue
        // creating descendants after that identity or an ancestor is stopped.
        while let Some(id) = parent_id {
            let parent = self
                .rows
                .iter()
                .find(|row| row.id == id)
                .ok_or_else(|| invalid("SubWorker view parent is missing"))?;
            if parent.stop_requested {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "SubWorker view parent has explicit stop intent",
                ));
            }
            parent_id = parent.parent_id;
        }
        Ok(())
    }

    fn apply(
        &mut self,
        parent_id: Option<Uuid>,
        mutation: &Mutation,
    ) -> io::Result<(ChildRecord, bool)> {
        if let Mutation::EnsureOperation {
            operation_id,
            name,
            config,
        } = mutation
        {
            validate_input(operation_id, name)?;
            if let Some(row) = self
                .rows
                .iter()
                .find(|row| row.parent_id == parent_id && row.operation_id == *operation_id)
            {
                if row.name != *name || row.config != *config {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "SubWorker operation key was used with different input",
                    ));
                }
                return Ok((row.clone(), false));
            }
            let row = ChildRecord {
                id: Uuid::now_v7(),
                parent_id,
                name: name.clone(),
                operation_id: operation_id.clone(),
                config: config.clone(),
                review_binding: None,
                registered: false,
                creation_started: false,
                stop_requested: false,
                last_error: None,
                initial_input_id: Uuid::now_v7().to_string(),
                last_notified_source: None,
            };
            self.rows.push(row.clone());
            return Ok((row, true));
        }
        let id = match mutation {
            Mutation::MarkCreationStarted(id)
            | Mutation::MarkRegistered(id)
            | Mutation::RequestStop(id)
            | Mutation::RecordError { id, .. }
            | Mutation::MarkNotified { id, .. }
            | Mutation::BindReview { id, .. } => *id,
            Mutation::EnsureOperation { .. } => unreachable!(),
        };
        // Check scope before taking a mutable reference; UUID possession is not
        // authority to mutate a sibling, ancestor or grandchild.
        self.direct_child(parent_id, id)?;
        let row = self
            .rows
            .iter_mut()
            .find(|row| row.id == id)
            .expect("direct child exists");
        let before = row.clone();
        match mutation {
            Mutation::MarkCreationStarted(_) | Mutation::MarkRegistered(_) => {
                if row.stop_requested {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "cannot register a stopped SubWorker identity",
                    ));
                }
                row.creation_started = true;
                if matches!(mutation, Mutation::MarkRegistered(_)) {
                    row.registered = true;
                }
            }
            Mutation::BindReview { binding, .. } => {
                if row.stop_requested
                    || row
                        .review_binding
                        .as_ref()
                        .is_some_and(|saved| saved != binding)
                {
                    return Err(invalid("cannot replace or revive a saved review binding"));
                }
                row.review_binding = Some(binding.clone());
            }
            Mutation::RequestStop(_) => row.stop_requested = true,
            Mutation::RecordError { error, .. } => row.last_error = error.clone(),
            Mutation::MarkNotified { source_id, .. } => {
                validate_source_id(source_id)?;
                row.last_notified_source = Some(source_id.clone());
            }
            Mutation::EnsureOperation { .. } => unreachable!(),
        }
        Ok((row.clone(), *row != before))
    }

    fn validate(&self) -> io::Result<()> {
        if self.version != REGISTRY_VERSION {
            return Err(invalid("unsupported SubWorker registry version"));
        }
        let mut ids = HashMap::new();
        let mut operations = HashSet::new();
        let mut inputs = HashSet::new();
        for row in &self.rows {
            validate_input(&row.operation_id, &row.name)
                .map_err(|_| invalid("invalid SubWorker registry name or operation key"))?;
            if row.id.is_nil() || ids.insert(row.id, row).is_some() {
                return Err(invalid("invalid or duplicate SubWorker identity"));
            }
            if !operations.insert((row.parent_id, row.operation_id.as_str())) {
                return Err(invalid("duplicate scoped SubWorker operation key"));
            }
            if let Some(source) = &row.last_notified_source {
                validate_source_id(source)
                    .map_err(|_| invalid("invalid SubWorker notification source cursor"))?;
            }
            if row.initial_input_id.is_empty() || !inputs.insert(row.initial_input_id.as_str()) {
                return Err(invalid(
                    "missing or duplicate SubWorker initial input identity",
                ));
            }
        }
        for row in &self.rows {
            let mut seen = HashSet::new();
            seen.insert(row.id);
            let mut parent_id = row.parent_id;
            while let Some(id) = parent_id {
                if !seen.insert(id) {
                    return Err(invalid("cycle in SubWorker registry parent links"));
                }
                let parent = ids
                    .get(&id)
                    .ok_or_else(|| invalid("unknown SubWorker registry parent"))?;
                parent_id = parent.parent_id;
            }
        }
        Ok(())
    }
}

fn validate_source_id(source_id: &str) -> io::Result<()> {
    if source_id.trim().is_empty() || source_id.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid SubWorker notification source ID",
        ));
    }
    Ok(())
}

fn validate_input(operation_id: &str, name: &str) -> io::Result<()> {
    if operation_id.trim().is_empty() || operation_id.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid SubWorker operation key",
        ));
    }
    session_store::validate_worker_name(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid SubWorker name"))
}

// Missing nullable fields are corruption, not an implicit root parent or a
// silently cleared error. `null` remains a valid explicit saved value.
fn required_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

fn creation_may_have_started() -> bool {
    true
}

fn decode(bytes: &[u8]) -> io::Result<Registry> {
    // Do not include serde diagnostics: unknown field names may be sensitive.
    let registry: Registry =
        serde_json::from_slice(bytes).map_err(|_| invalid("invalid SubWorker registry schema"))?;
    registry.validate()?;
    Ok(registry)
}

fn encode(registry: &Registry) -> io::Result<Vec<u8>> {
    serde_json::to_vec(registry).map_err(|_| invalid("cannot serialize SubWorker registry"))
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn pending_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "SubWorker registry publication failed; retry the exact pending operation before another mutation",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::fs;
    use std::path::PathBuf;

    #[derive(Clone, Copy)]
    enum Failure {
        None,
        BeforeRename,
        AfterRename,
    }

    // Real disk bytes and atomic replacement, with deterministic failures on
    // either side of rename. This tests the Feature's state machine, not the
    // Host external-storage implementation or its filesystem confinement.
    struct DiskStorage {
        dir: tempfile::TempDir,
        failure: Cell<Failure>,
        publishes: Cell<usize>,
    }

    impl DiskStorage {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
                failure: Cell::new(Failure::None),
                publishes: Cell::new(0),
            }
        }

        fn path(&self) -> PathBuf {
            self.dir.path().join("registry.json")
        }

        fn bytes(&self) -> Vec<u8> {
            fs::read(self.path()).unwrap()
        }
    }

    impl RegistryStorage for DiskStorage {
        fn read_registry(&self) -> io::Result<Option<Vec<u8>>> {
            match fs::read(self.path()) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            }
        }

        fn publish_registry(&self, bytes: &[u8]) -> io::Result<()> {
            self.publishes.set(self.publishes.get() + 1);
            let failure = self.failure.replace(Failure::None);
            let temporary = self.dir.path().join("registry.next");
            fs::write(&temporary, bytes)?;
            fs::File::open(&temporary)?.sync_all()?;
            if matches!(failure, Failure::BeforeRename) {
                return Err(io::Error::other("injected failure before rename"));
            }
            fs::rename(temporary, self.path())?;
            if matches!(failure, Failure::AfterRename) {
                return Err(io::Error::other("injected failure after rename"));
            }
            Ok(())
        }
    }

    fn config() -> Value {
        serde_json::json!({
            "scope": [{"target": "src", "permission": "read"}],
            "cwd": "src",
            "command": false,
            "attachments": [{"alias": "repo", "connection_id": "saved-connection"}]
        })
    }

    fn operation_mutation(operation_id: &str, name: &str) -> Mutation {
        Mutation::EnsureOperation {
            operation_id: operation_id.to_owned(),
            name: name.to_owned(),
            config: config(),
        }
    }

    fn ensure_operation(
        state: &mut RegistryState,
        disk: &DiskStorage,
        parent: Option<Uuid>,
        operation: &str,
        name: &str,
    ) -> ChildRecord {
        state
            .mutate(disk, parent, operation_mutation(operation, name))
            .unwrap()
    }

    #[test]
    fn disk_ensure_operation_reopen_and_exact_idempotency() {
        let disk = DiskStorage::new();
        let mut state = RegistryState::open(&disk).unwrap();
        assert!(decode(&disk.bytes()).unwrap().rows.is_empty());
        let child = ensure_operation(&mut state, &disk, None, "spawn-1", "reader");
        assert!(!child.id.is_nil());
        assert!(!child.initial_input_id.is_empty());
        assert!(!child.registered);
        assert!(!child.stop_requested);
        assert_eq!(child.config, config());
        let saved_bytes = disk.bytes();
        let publishes = disk.publishes.get();
        drop(state);
        let mut state = RegistryState::open(&disk).unwrap();
        assert_eq!(
            ensure_operation(&mut state, &disk, None, "spawn-1", "reader"),
            child
        );
        assert_eq!(disk.bytes(), saved_bytes);
        assert_eq!(disk.publishes.get(), publishes);
        assert_eq!(state.rows(&disk, None).unwrap(), vec![child]);
        // Recording an operation does not create Session/manifest/Segment side effects.
        assert_eq!(fs::read_dir(disk.dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn operation_key_binds_name_and_exact_config() {
        let disk = DiskStorage::new();
        let mut state = RegistryState::open(&disk).unwrap();
        ensure_operation(&mut state, &disk, None, "key", "reader");
        let before = disk.bytes();
        let changed = Mutation::EnsureOperation {
            operation_id: "key".to_owned(),
            name: "reader".to_owned(),
            config: serde_json::json!({"scope": [], "command": true}),
        };
        for mutation in [changed, operation_mutation("key", "different")] {
            assert_eq!(
                state.mutate(&disk, None, mutation).unwrap_err().kind(),
                io::ErrorKind::AlreadyExists
            );
        }
        assert_eq!(disk.bytes(), before);
    }

    #[test]
    fn same_name_operations_retain_distinct_evidence_and_exact_replay() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Arc::new(FeatureExternalStorage::open(temp.path()).unwrap());
        let root = SubWorkerPersistence::root(storage.clone()).unwrap();
        let old = root.ensure_operation("old", "reader", config()).unwrap();
        root.mark_registered(old.id).unwrap();
        root.record_error(old.id, Some("saved error".to_owned()))
            .unwrap();
        root.mark_notified(old.id, "source:started").unwrap();
        let old = root.row(old.id).unwrap();
        let mut new_config = config();
        new_config["cwd"] = serde_json::json!(".");
        let new = root
            .ensure_operation("new", "reader", new_config.clone())
            .unwrap();
        assert_ne!(old.id, new.id);
        assert_ne!(old.initial_input_id, new.initial_input_id);
        assert!(!old.stop_requested && !new.stop_requested);
        assert_eq!(root.rows().unwrap(), vec![old.clone(), new.clone()]);
        assert_eq!(root.row(old.id).unwrap(), old);
        assert_eq!(root.row(new.id).unwrap(), new);
        assert_eq!(
            root.get("reader").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(root.get("missing").unwrap(), None);
        assert_eq!(
            root.find_operation("old", "reader", &config()).unwrap(),
            Some(old.clone())
        );
        assert_eq!(
            root.find_operation("new", "reader", &new_config).unwrap(),
            Some(new.clone())
        );
        assert_eq!(
            root.find_operation("absent", "reader", &config()).unwrap(),
            None
        );
        let bytes = storage.read_registry().unwrap().unwrap();
        for (name, config) in [("other", config()), ("reader", new_config.clone())] {
            assert_eq!(
                root.find_operation("old", name, &config)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::AlreadyExists
            );
        }
        assert_eq!(storage.read_registry().unwrap().unwrap(), bytes);
        assert!(!temp.path().join("children").exists());
        drop(root);
        drop(storage);

        let storage = Arc::new(FeatureExternalStorage::open(temp.path()).unwrap());
        let root = SubWorkerPersistence::root(storage.clone()).unwrap();
        assert_eq!(root.rows().unwrap(), vec![old.clone(), new.clone()]);
        assert_eq!(
            root.ensure_operation("old", "reader", config()).unwrap(),
            old
        );
        assert_eq!(
            root.ensure_operation("new", "reader", new_config).unwrap(),
            new
        );
        assert_eq!(storage.read_registry().unwrap().unwrap(), bytes);
        assert_eq!(
            root.get("reader").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn stop_reuse_retains_old_identity_and_replay_never_redirects() {
        let disk = DiskStorage::new();
        let mut state = RegistryState::open(&disk).unwrap();
        let old = ensure_operation(&mut state, &disk, None, "old", "reader");
        state
            .mutate(&disk, None, Mutation::MarkRegistered(old.id))
            .unwrap();
        state
            .mutate(
                &disk,
                None,
                Mutation::RecordError {
                    id: old.id,
                    error: Some("saved error".to_owned()),
                },
            )
            .unwrap();
        state
            .mutate(&disk, None, Mutation::RequestStop(old.id))
            .unwrap();
        let new = ensure_operation(&mut state, &disk, None, "new", "reader");
        assert_ne!(new.id, old.id);
        assert_ne!(new.initial_input_id, old.initial_input_id);
        let mut reopened = RegistryState::open(&disk).unwrap();
        let replay = ensure_operation(&mut reopened, &disk, None, "old", "reader");
        assert_eq!(replay.id, old.id);
        assert!(replay.registered && replay.stop_requested);
        assert_eq!(replay.last_error.as_deref(), Some("saved error"));
        let rows = reopened.rows(&disk, None).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows.iter()
                .find(|row| row.name == "reader" && !row.stop_requested),
            Some(&new)
        );
        assert_eq!(
            reopened.check_child(&disk, None, old.id, false).unwrap().id,
            old.id
        );
        assert!(reopened.check_child(&disk, None, old.id, true).is_err());
        assert!(
            reopened
                .mutate(&disk, None, Mutation::MarkRegistered(old.id))
                .is_err()
        );
    }

    #[test]
    fn parent_views_cannot_address_siblings_ancestors_or_grandchildren() {
        let disk = DiskStorage::new();
        let mut state = RegistryState::open(&disk).unwrap();
        let a = ensure_operation(&mut state, &disk, None, "a", "a");
        let b = ensure_operation(&mut state, &disk, None, "b", "b");
        state.check_child(&disk, None, a.id, true).unwrap();
        // Same local key/name is independent under different parents.
        let aa = ensure_operation(&mut state, &disk, Some(a.id), "local-key", "local-name");
        let ba = ensure_operation(&mut state, &disk, Some(b.id), "local-key", "local-name");
        assert_ne!(aa.id, ba.id);
        assert_eq!(state.rows(&disk, Some(a.id)).unwrap(), vec![aa.clone()]);
        assert_eq!(state.rows(&disk, None).unwrap().len(), 2);
        for (parent, id) in [
            (None, aa.id),
            (Some(a.id), b.id),
            (Some(a.id), a.id),
            (Some(a.id), ba.id),
        ] {
            assert!(state.check_child(&disk, parent, id, false).is_err());
            assert!(
                state
                    .mutate(&disk, parent, Mutation::RequestStop(id))
                    .is_err()
            );
            assert!(
                state
                    .mutate(&disk, parent, Mutation::MarkRegistered(id))
                    .is_err()
            );
            assert!(
                state
                    .mutate(&disk, parent, Mutation::RecordError { id, error: None })
                    .is_err()
            );
            assert!(
                state
                    .mutate(
                        &disk,
                        parent,
                        Mutation::MarkNotified {
                            id,
                            source_id: "source".to_owned()
                        }
                    )
                    .is_err()
            );
        }
        let arbitrary_parent = Some(Uuid::now_v7());
        assert!(state.rows(&disk, arbitrary_parent).is_err());
        assert!(
            state
                .mutate(
                    &disk,
                    arbitrary_parent,
                    operation_mutation("invalid", "invalid")
                )
                .is_err()
        );
        state
            .mutate(&disk, None, Mutation::RequestStop(a.id))
            .unwrap();
        // Existing derived views are also fenced after ancestor stop.
        assert!(state.rows(&disk, Some(a.id)).is_err());
        assert!(state.rows(&disk, Some(aa.id)).is_err());
        assert!(
            state
                .mutate(&disk, Some(a.id), operation_mutation("late", "late"))
                .is_err()
        );
        assert_eq!(state.rows(&disk, Some(b.id)).unwrap(), vec![ba]);
    }

    #[test]
    fn before_rename_rolls_back_and_only_exact_pending_retry_preserves_ids() {
        let disk = DiskStorage::new();
        let mut state = RegistryState::open(&disk).unwrap();
        let before = disk.bytes();
        disk.failure.set(Failure::BeforeRename);
        assert!(
            state
                .mutate(&disk, None, operation_mutation("key", "reader"))
                .is_err()
        );
        assert_eq!(disk.bytes(), before);
        assert!(state.registry.rows.is_empty());
        let candidate = state.pending.as_ref().unwrap().result.clone();
        let exact_bytes = state.pending.as_ref().unwrap().bytes.clone();
        // Reading old bytes does not discard the pending request/key/UUID.
        assert!(state.rows(&disk, None).unwrap().is_empty());
        assert_eq!(
            state
                .mutate(&disk, None, operation_mutation("other", "reader"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            state
                .mutate(&disk, None, operation_mutation("key", "changed"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            ensure_operation(&mut state, &disk, None, "key", "reader"),
            candidate
        );
        assert_eq!(disk.bytes(), exact_bytes);
        assert!(state.pending.is_none());
    }

    #[test]
    fn unpublished_creation_fence_only_exact_operation_reconciles_original_allocation() {
        let disk = DiskStorage::new();
        let mut state = RegistryState::open(&disk).unwrap();
        let child = ensure_operation(&mut state, &disk, None, "key", "reader");
        let original = disk.bytes();
        disk.failure.set(Failure::BeforeRename);
        assert!(
            state
                .mutate(&disk, None, Mutation::MarkCreationStarted(child.id))
                .is_err()
        );
        let pending = state.pending.as_ref().unwrap().bytes.clone();
        let publishes = disk.publishes.get();
        for mutation in [
            operation_mutation("other", "reader"),
            operation_mutation("key", "changed"),
            Mutation::EnsureOperation {
                operation_id: "key".into(),
                name: "reader".into(),
                config: serde_json::json!({"command": true}),
            },
            Mutation::MarkRegistered(child.id),
        ] {
            assert_eq!(
                state.mutate(&disk, None, mutation).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            assert_eq!(state.pending.as_ref().unwrap().bytes, pending);
            assert_eq!(disk.bytes(), original);
        }
        assert_eq!(
            ensure_operation(&mut state, &disk, None, "key", "reader"),
            child
        );
        assert!(state.pending.is_none());
        assert_eq!(
            disk.publishes.get(),
            publishes,
            "do not fence an unused scaffold during operation replay"
        );
        assert_eq!(disk.bytes(), original);
        state
            .mutate(&disk, None, Mutation::MarkCreationStarted(child.id))
            .unwrap();
        assert!(state.rows(&disk, None).unwrap()[0].creation_started);
    }

    #[test]
    fn after_rename_error_reconciles_bytes_without_republishing() {
        let disk = DiskStorage::new();
        let mut state = RegistryState::open(&disk).unwrap();
        disk.failure.set(Failure::AfterRename);
        assert!(
            state
                .mutate(&disk, None, operation_mutation("key", "reader"))
                .is_err()
        );
        assert!(state.registry.rows.is_empty());
        let candidate = state.pending.as_ref().unwrap().result.clone();
        assert_eq!(disk.bytes(), state.pending.as_ref().unwrap().bytes);
        let publishes = disk.publishes.get();
        assert_eq!(
            ensure_operation(&mut state, &disk, None, "key", "reader"),
            candidate
        );
        assert_eq!(disk.publishes.get(), publishes);
        assert!(state.pending.is_none());
        let mut reopened = RegistryState::open(&disk).unwrap();
        assert_eq!(reopened.rows(&disk, None).unwrap(), vec![candidate]);
    }

    #[test]
    fn lifecycle_publication_errors_also_rollback_and_reconcile() {
        let disk = DiskStorage::new();
        let mut state = RegistryState::open(&disk).unwrap();
        let child = ensure_operation(&mut state, &disk, None, "key", "reader");
        disk.failure.set(Failure::AfterRename);
        assert!(
            state
                .mutate(&disk, None, Mutation::RequestStop(child.id))
                .is_err()
        );
        assert!(!state.registry.rows[0].stop_requested);
        // Next operation observes the exact stopped candidate, not old intent.
        assert!(state.rows(&disk, None).unwrap()[0].stop_requested);
        assert!(state.check_child(&disk, None, child.id, true).is_err());
        let replacement = ensure_operation(&mut state, &disk, None, "replacement", "reader");
        assert_ne!(replacement.id, child.id);
    }

    #[test]
    fn missing_corrupt_and_unrecognized_known_bytes_fail_closed() {
        for replacement in [
            None,
            Some(b"{broken".to_vec()),
            Some(b"{\"version\":1,\"rows\":[]}\n".to_vec()),
        ] {
            let disk = DiskStorage::new();
            let mut state = RegistryState::open(&disk).unwrap();
            let publishes = disk.publishes.get();
            match replacement {
                None => fs::remove_file(disk.path()).unwrap(),
                Some(bytes) => fs::write(disk.path(), bytes).unwrap(),
            }
            assert!(state.rows(&disk, None).is_err());
            assert!(
                state
                    .mutate(&disk, None, operation_mutation("key", "reader"))
                    .is_err()
            );
            assert_eq!(disk.publishes.get(), publishes);
        }
        let disk = DiskStorage::new();
        fs::write(disk.path(), b"not JSON").unwrap();
        assert!(RegistryState::open(&disk).is_err());
        assert_eq!(disk.bytes(), b"not JSON");
        assert_eq!(disk.publishes.get(), 0);
    }

    #[test]
    fn corrupt_registry_during_unknown_publication_retains_exact_candidate() {
        let disk = DiskStorage::new();
        let mut state = RegistryState::open(&disk).unwrap();
        disk.failure.set(Failure::AfterRename);
        assert!(
            state
                .mutate(&disk, None, operation_mutation("key", "reader"))
                .is_err()
        );
        let pending = state.pending.as_ref().unwrap().bytes.clone();
        fs::write(disk.path(), b"broken").unwrap();
        assert!(state.rows(&disk, None).is_err());
        assert!(
            state
                .mutate(&disk, None, operation_mutation("key", "reader"))
                .is_err()
        );
        assert_eq!(state.pending.as_ref().unwrap().bytes, pending);
        assert_eq!(disk.bytes(), b"broken");
    }

    #[test]
    fn legacy_rows_without_allocation_evidence_cannot_be_treated_as_unused_identities() {
        let disk = DiskStorage::new();
        let mut state = RegistryState::open(&disk).unwrap();
        let row = ensure_operation(&mut state, &disk, None, "old-operation", "child");
        assert!(!row.creation_started);
        let mut old: Value = serde_json::from_slice(&disk.bytes()).unwrap();
        old["rows"][0]
            .as_object_mut()
            .unwrap()
            .remove("creation_started");
        let decoded = decode(&serde_json::to_vec(&old).unwrap()).unwrap();
        let mut expected = row;
        expected.creation_started = true;
        assert_eq!(decoded.rows, vec![expected]);
        assert!(decode(&encode(&decoded).unwrap()).unwrap().rows[0].creation_started);
    }

    #[test]
    fn v1_v2_migration_preserves_evidence_and_defaults_missing_creation_fences() {
        for version in [1, 2] {
            let disk = DiskStorage::new();
            let mut state = RegistryState::open(&disk).unwrap();
            let root = ensure_operation(&mut state, &disk, None, "original-root", "parent");
            let child = ensure_operation(
                &mut state,
                &disk,
                Some(root.id),
                "original-child",
                "reviewer",
            );
            if version == 2 {
                let binding = serde_json::from_value(serde_json::json!({
                    "version": 1,
                    "workspace_id": "workspace",
                    "context": {"ticket_id": "ticket", "merge_request_id": "mr"},
                    "capability_token": "private-test-capability",
                    "child_session_id": "retained-session",
                    "request_event_id": "original-request",
                    "subject_ref": "subject"
                }))
                .unwrap();
                state
                    .mutate(
                        &disk,
                        Some(root.id),
                        Mutation::BindReview {
                            id: child.id,
                            binding,
                        },
                    )
                    .unwrap();
            }
            for mutation in [
                Mutation::MarkRegistered(child.id),
                Mutation::RecordError {
                    id: child.id,
                    error: Some("retained error".to_owned()),
                },
                Mutation::MarkNotified {
                    id: child.id,
                    source_id: "source:retained".to_owned(),
                },
                Mutation::RequestStop(child.id),
            ] {
                state.mutate(&disk, Some(root.id), mutation).unwrap();
            }
            ensure_operation(&mut state, &disk, Some(root.id), "replacement", "reviewer");
            let mut expected = state.registry.clone();
            // Missing evidence is conservative, while explicit false is retained.
            expected.rows[0].creation_started = true;
            let mut legacy: Value = serde_json::from_slice(&disk.bytes()).unwrap();
            legacy["version"] = Value::from(version);
            legacy["rows"][0]
                .as_object_mut()
                .unwrap()
                .remove("creation_started");
            if version == 1 {
                for row in legacy["rows"].as_array_mut().unwrap() {
                    row.as_object_mut().unwrap().remove("review_binding");
                }
            }
            fs::write(disk.path(), serde_json::to_vec(&legacy).unwrap()).unwrap();
            drop(state);
            let mut migrated = RegistryState::open(&disk).unwrap();
            assert_eq!(migrated.registry.version, REGISTRY_VERSION);
            assert_eq!(migrated.registry.rows, expected.rows);
            assert_eq!(
                ensure_operation(&mut migrated, &disk, None, "original-root", "parent"),
                expected.rows[0]
            );
            assert_eq!(
                ensure_operation(
                    &mut migrated,
                    &disk,
                    Some(root.id),
                    "original-child",
                    "reviewer"
                ),
                expected.rows[1]
            );
            let committed = disk.bytes();
            let publishes = disk.publishes.get();
            assert_eq!(decode(&committed).unwrap().rows, expected.rows);
            assert_eq!(
                RegistryState::open(&disk).unwrap().registry.rows,
                expected.rows
            );
            assert_eq!(
                disk.publishes.get(),
                publishes,
                "do not republish an applied migration"
            );
        }
    }

    #[test]
    fn v1_v2_migration_publication_failure_preserves_original_or_reopens_candidate() {
        for version in [1, 2] {
            for failure in [Failure::BeforeRename, Failure::AfterRename] {
                let disk = DiskStorage::new();
                let mut state = RegistryState::open(&disk).unwrap();
                let expected = ensure_operation(&mut state, &disk, None, "original", "child");
                let mut legacy: Value = serde_json::from_slice(&disk.bytes()).unwrap();
                legacy["version"] = Value::from(version);
                if version == 1 {
                    legacy["rows"][0]
                        .as_object_mut()
                        .unwrap()
                        .remove("review_binding");
                }
                let bytes = serde_json::to_vec(&legacy).unwrap();
                fs::write(disk.path(), &bytes).unwrap();
                disk.failure.set(failure);
                assert!(RegistryState::open(&disk).is_err());
                if matches!(failure, Failure::BeforeRename) {
                    assert_eq!(disk.bytes(), bytes);
                } else {
                    assert_eq!(decode(&disk.bytes()).unwrap().rows, vec![expected.clone()]);
                }
                let reopened = RegistryState::open(&disk).unwrap();
                assert_eq!(reopened.registry.rows, vec![expected]);
                assert!(reopened.registry.rows[0].review_binding.is_none());
            }
        }
    }

    #[test]
    fn schema_rejects_unknown_versions_fields_missing_links_and_duplicate_identity() {
        let disk = DiskStorage::new();
        let mut state = RegistryState::open(&disk).unwrap();
        ensure_operation(&mut state, &disk, None, "a", "a");
        let valid: Value = serde_json::from_slice(&disk.bytes()).unwrap();
        for invalid in [
            serde_json::json!({"version": 4, "rows": []}),
            serde_json::json!({"version": 1}),
            serde_json::json!({"version": 1, "rows": [], "extra": true}),
        ] {
            assert!(decode(&serde_json::to_vec(&invalid).unwrap()).is_err());
        }
        for field in ["parent_id", "last_error", "registered", "initial_input_id"] {
            let mut missing = valid.clone();
            missing["rows"][0].as_object_mut().unwrap().remove(field);
            assert!(
                decode(&serde_json::to_vec(&missing).unwrap()).is_err(),
                "missing {field}"
            );
        }
        let mut duplicate = valid;
        let row = duplicate["rows"][0].clone();
        duplicate["rows"].as_array_mut().unwrap().push(row);
        assert!(decode(&serde_json::to_vec(&duplicate).unwrap()).is_err());
    }

    #[test]
    fn schema_rejects_orphans_cycles_and_duplicate_scoped_keys_and_inputs() {
        let disk = DiskStorage::new();
        let mut state = RegistryState::open(&disk).unwrap();
        let a = ensure_operation(&mut state, &disk, None, "a", "a");
        let b = ensure_operation(&mut state, &disk, None, "b", "b");
        let valid = state.registry.clone();
        let mut bad = valid.clone();
        bad.rows[0].parent_id = Some(Uuid::now_v7());
        assert!(bad.validate().is_err());
        bad = valid.clone();
        bad.rows[0].parent_id = Some(a.id);
        assert!(bad.validate().is_err());
        bad = valid.clone();
        bad.rows[0].parent_id = Some(b.id);
        bad.rows[1].parent_id = Some(a.id);
        assert!(bad.validate().is_err());
        bad = valid.clone();
        bad.rows[1].operation_id = bad.rows[0].operation_id.clone();
        assert!(bad.validate().is_err());
        bad = valid.clone();
        bad.rows[1].initial_input_id = bad.rows[0].initial_input_id.clone();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn production_storage_clones_serialize_identical_operations_and_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Arc::new(FeatureExternalStorage::open(temp.path()).unwrap());
        let root = SubWorkerPersistence::root(storage.clone()).unwrap();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let root = root.clone();
                std::thread::spawn(move || {
                    root.ensure_operation("same-key", "reader", config())
                        .unwrap()
                })
            })
            .collect();
        let children: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        assert!(children.iter().all(|row| *row == children[0]));
        let child = children[0].clone();
        assert_eq!(root.rows().unwrap(), vec![child.clone()]);
        assert_eq!(root.get("reader").unwrap(), Some(child.clone()));
        let bytes = storage.read_registry().unwrap().unwrap();
        assert!(!temp.path().join("children").exists());
        drop(root);
        drop(storage);
        let storage = Arc::new(FeatureExternalStorage::open(temp.path()).unwrap());
        let root = SubWorkerPersistence::root(storage.clone()).unwrap();
        assert_eq!(
            root.ensure_operation("same-key", "reader", config())
                .unwrap(),
            child
        );
        assert_eq!(storage.read_registry().unwrap().unwrap(), bytes);
        root.record_error(child.id, Some("startup failed".to_owned()))
            .unwrap();
        root.record_error(child.id, None).unwrap();
        assert_eq!(root.get("reader").unwrap().unwrap().last_error, None);
        fs::write(temp.path().join("registry.json"), b"corrupt").unwrap();
        assert!(root.rows().is_err());
        assert!(
            root.ensure_operation("another", "another", config())
                .is_err()
        );
        assert_eq!(
            fs::read(temp.path().join("registry.json")).unwrap(),
            b"corrupt"
        );
    }

    #[test]
    #[cfg(feature = "test-support")]
    fn corrupt_canonical_registry_is_not_repaired_from_real_unpublished_temp() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Arc::new(FeatureExternalStorage::open(temp.path()).unwrap());
        let root = SubWorkerPersistence::root(storage.clone()).unwrap();
        root.ensure_operation("real", "real", config()).unwrap();
        let valid = storage.read_registry().unwrap().unwrap();
        drop(root);
        storage
            .after_registry_temp_sync(|_| {
                Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "post-sync fault",
                ))
            })
            .unwrap();
        assert!(storage.publish_registry(&valid).is_err());
        fs::write(temp.path().join("registry.json"), b"corrupt canonical").unwrap();
        drop(storage);
        let storage = Arc::new(FeatureExternalStorage::open(temp.path()).unwrap());
        assert!(SubWorkerPersistence::root(storage.clone()).is_err());
        assert_eq!(
            storage.read_registry().unwrap().unwrap(),
            b"corrupt canonical"
        );
        assert!(!temp.path().join("children").exists());
    }

    #[test]
    fn production_child_view_and_store_acquisition_are_direct_id_limited() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Arc::new(FeatureExternalStorage::open(temp.path()).unwrap());
        let root = SubWorkerPersistence::root(storage).unwrap();
        let a = root.ensure_operation("a", "a", config()).unwrap();
        let b = root.ensure_operation("b", "b", config()).unwrap();
        let a_view = root.child(a.id).unwrap();
        let grandchild = a_view
            .ensure_operation("g", "grandchild", config())
            .unwrap();
        assert_eq!(a_view.rows().unwrap(), vec![grandchild.clone()]);
        assert_eq!(a_view.get("a").unwrap(), None);
        assert_eq!(root.row(a.id).unwrap(), a);
        assert_eq!(a_view.row(grandchild.id).unwrap(), grandchild);
        for result in [
            root.row(grandchild.id),
            a_view.row(b.id),
            a_view.row(a.id),
            root.row(Uuid::now_v7()),
        ] {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        }
        assert!(root.child(grandchild.id).is_err());
        assert!(a_view.child(b.id).is_err());
        assert!(a_view.child_store(b.id, true).is_err());
        assert!(root.child_store(grandchild.id, true).is_err());
        assert!(root.child_store(Uuid::now_v7(), true).is_err());
        assert!(!temp.path().join("children").exists());
        let store = a_view.child_store(grandchild.id, true).unwrap();
        assert!(
            temp.path()
                .join("children")
                .join(grandchild.id.to_string())
                .join("session")
                .is_dir()
        );
        drop(store);
        root.request_stop(a.id).unwrap();
        assert!(root.row(a.id).unwrap().stop_requested);
        assert!(a_view.row(grandchild.id).is_err());
        assert!(root.child(a.id).is_err());
        assert!(a_view.ensure_operation("late", "late", config()).is_err());
        let replacement = root.ensure_operation("new-a", "a", config()).unwrap();
        assert_ne!(replacement.id, a.id);
        assert_eq!(root.get("a").unwrap(), Some(replacement));
        assert!(
            root.rows()
                .unwrap()
                .iter()
                .any(|row| row.id == a.id && row.stop_requested)
        );
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn production_store_reopen_keeps_old_session_separate_from_reused_name() {
        use session_store::{Store, WorkerActiveSegmentRef, WorkerMetadata, WorkerMetadataStore};

        let temp = tempfile::tempdir().unwrap();
        let storage = Arc::new(FeatureExternalStorage::open(temp.path()).unwrap());
        let root = SubWorkerPersistence::root(storage.clone()).unwrap();
        let old = root.ensure_operation("old", "reader", config()).unwrap();
        let store = root.child_store(old.id, true).unwrap();
        let session = session_store::new_session_id();
        let segment = session_store::new_segment_id();
        store.create_segment(session, segment, &[]).unwrap();
        store
            .write(&WorkerMetadata::new(
                "reader",
                Some(WorkerActiveSegmentRef::active_segment(session, segment)),
            ))
            .unwrap();
        root.mark_registered(old.id).unwrap();
        root.request_stop(old.id).unwrap();
        let new = root.ensure_operation("new", "reader", config()).unwrap();
        let new_store = root.child_store(new.id, true).unwrap();
        assert_eq!(new_store.session_id().unwrap(), None);
        assert_ne!(new.id, old.id);
        drop(new_store);
        drop(store);
        drop(root);
        drop(storage);

        let storage = Arc::new(FeatureExternalStorage::open(temp.path()).unwrap());
        let root = SubWorkerPersistence::root(storage).unwrap();
        let retained = root.child_store(old.id, false).unwrap();
        assert_eq!(retained.session_id().unwrap(), Some(session));
        assert!(retained.exists(session, segment).unwrap());
        assert!(root.child_store(old.id, true).is_err());
        assert_eq!(root.get("reader").unwrap().unwrap().id, new.id);
        assert_eq!(
            root.ensure_operation("old", "reader", config()).unwrap().id,
            old.id
        );
        let registry_bytes = fs::read(temp.path().join("registry.json")).unwrap();
        let registry_text = String::from_utf8(registry_bytes).unwrap();
        assert!(!registry_text.contains(&session.to_string()));
        assert!(!registry_text.contains(&segment.to_string()));
    }

    #[test]
    fn notification_cursor_is_durable_idempotent_and_does_not_follow_reused_names() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Arc::new(FeatureExternalStorage::open(temp.path()).unwrap());
        let root = SubWorkerPersistence::root(storage.clone()).unwrap();
        let old = root.ensure_operation("old", "reader", config()).unwrap();
        assert_eq!(old.last_notified_source, None);
        root.mark_notified(old.id, "source:started").unwrap();
        let before = storage.read_registry().unwrap().unwrap();
        root.mark_notified(old.id, "source:started").unwrap();
        assert_eq!(storage.read_registry().unwrap().unwrap(), before);
        root.request_stop(old.id).unwrap();
        let new = root.ensure_operation("new", "reader", config()).unwrap();
        root.mark_notified(old.id, "source:stopped").unwrap();
        assert_eq!(root.get("reader").unwrap().unwrap(), new);
        assert_eq!(new.last_notified_source, None);
        assert_eq!(
            root.ensure_operation("old", "reader", config())
                .unwrap()
                .last_notified_source
                .as_deref(),
            Some("source:stopped")
        );
        for source in ["", "  ", "invalid\0source"] {
            assert_eq!(
                root.mark_notified(new.id, source).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(root.get("reader").unwrap().unwrap().config, config());
        drop(root);
        drop(storage);
        let storage = Arc::new(FeatureExternalStorage::open(temp.path()).unwrap());
        let root = SubWorkerPersistence::root(storage).unwrap();
        let rows = root.rows().unwrap();
        assert_eq!(
            rows.iter()
                .find(|row| row.id == old.id)
                .unwrap()
                .last_notified_source
                .as_deref(),
            Some("source:stopped")
        );
        assert_eq!(
            rows.iter()
                .find(|row| row.id == new.id)
                .unwrap()
                .last_notified_source,
            None
        );
    }

    #[test]
    fn notification_cursor_publication_recovers_both_sides_of_rename() {
        for failure in [Failure::BeforeRename, Failure::AfterRename] {
            let disk = DiskStorage::new();
            let mut state = RegistryState::open(&disk).unwrap();
            let child = ensure_operation(&mut state, &disk, None, "key", "reader");
            let mark = Mutation::MarkNotified {
                id: child.id,
                source_id: "source:1".to_owned(),
            };
            disk.failure.set(failure);
            assert!(state.mutate(&disk, None, mark.clone()).is_err());
            assert_eq!(state.registry.rows[0].last_notified_source, None);
            let candidate = state.pending.as_ref().unwrap().bytes.clone();
            let publishes = disk.publishes.get();
            if matches!(failure, Failure::BeforeRename) {
                assert_eq!(
                    state.rows(&disk, None).unwrap()[0].last_notified_source,
                    None
                );
                let later = Mutation::MarkNotified {
                    id: child.id,
                    source_id: "source:2".to_owned(),
                };
                assert_eq!(
                    state.mutate(&disk, None, later).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
            }
            let marked = state.mutate(&disk, None, mark.clone()).unwrap();
            assert_eq!(marked.last_notified_source.as_deref(), Some("source:1"));
            assert_eq!(disk.bytes(), candidate);
            let expected_publishes =
                publishes + usize::from(matches!(failure, Failure::BeforeRename));
            assert_eq!(disk.publishes.get(), expected_publishes);
            state.mutate(&disk, None, mark).unwrap();
            assert_eq!(disk.publishes.get(), expected_publishes);
            let mut reopened = RegistryState::open(&disk).unwrap();
            assert_eq!(
                reopened.rows(&disk, None).unwrap()[0]
                    .last_notified_source
                    .as_deref(),
                Some("source:1")
            );
        }
    }

    #[test]
    fn missing_or_invalid_saved_notification_cursors_fail_closed() {
        let disk = DiskStorage::new();
        let mut state = RegistryState::open(&disk).unwrap();
        ensure_operation(&mut state, &disk, None, "key", "reader");
        let mut legacy: Value = serde_json::from_slice(&disk.bytes()).unwrap();
        legacy["rows"][0]
            .as_object_mut()
            .unwrap()
            .remove("last_notified_source");
        let bytes = serde_json::to_vec(&legacy).unwrap();
        fs::write(disk.path(), &bytes).unwrap();
        drop(state);
        assert!(RegistryState::open(&disk).is_err());
        assert_eq!(disk.bytes(), bytes);
        for invalid in [
            serde_json::json!(""),
            serde_json::json!(" "),
            serde_json::json!(17),
        ] {
            let mut corrupt = legacy.clone();
            corrupt["rows"][0]["last_notified_source"] = invalid;
            assert!(decode(&serde_json::to_vec(&corrupt).unwrap()).is_err());
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn metadata_read_is_scoped_and_precedes_materialized_session_open() {
        use session_store::{WorkerActiveSegmentRef, WorkerMetadataStore};

        let temp = tempfile::tempdir().unwrap();
        let storage = Arc::new(FeatureExternalStorage::open(temp.path()).unwrap());
        let root = SubWorkerPersistence::root(storage.clone()).unwrap();
        let a = root.ensure_operation("a", "a", config()).unwrap();
        let b = root.ensure_operation("b", "b", config()).unwrap();
        let a_view = root.child(a.id).unwrap();
        let grandchild = a_view
            .ensure_operation("g", "grandchild", config())
            .unwrap();
        for result in [
            root.read_child_metadata(grandchild.id),
            a_view.read_child_metadata(b.id),
            root.read_child_metadata(Uuid::now_v7()),
        ] {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        }
        assert!(!temp.path().join("children").exists());
        assert!(a_view.read_child_metadata(grandchild.id).is_err());
        assert!(!temp.path().join("children").exists());
        let store = a_view.child_store(grandchild.id, true).unwrap();
        assert!(a_view.read_child_metadata(grandchild.id).is_err());
        let pending_session = session_store::new_session_id();
        let metadata = WorkerMetadata::new(
            "grandchild",
            Some(WorkerActiveSegmentRef::pending_segment(pending_session)),
        );
        store.write(&metadata).unwrap();
        let registry_bytes = storage.read_registry().unwrap().unwrap();
        assert_eq!(a_view.read_child_metadata(grandchild.id).unwrap(), metadata);
        assert!(a_view.child_store(grandchild.id, false).is_err());
        assert!(
            !temp
                .path()
                .join("children")
                .join(grandchild.id.to_string())
                .join("session/session.json")
                .exists()
        );
        assert_eq!(storage.read_registry().unwrap().unwrap(), registry_bytes);
        assert_eq!(a_view.get("grandchild").unwrap().unwrap().config, config());
        a_view.request_stop(grandchild.id).unwrap();
        let replacement = a_view
            .ensure_operation("replacement", "grandchild", config())
            .unwrap();
        assert_eq!(a_view.read_child_metadata(grandchild.id).unwrap(), metadata);
        assert!(a_view.read_child_metadata(replacement.id).is_err());
        let metadata_path = temp
            .path()
            .join("children")
            .join(grandchild.id.to_string())
            .join("metadata.json");
        fs::write(&metadata_path, b"corrupt metadata").unwrap();
        assert!(a_view.read_child_metadata(grandchild.id).is_err());
        assert_eq!(fs::read(metadata_path).unwrap(), b"corrupt metadata");
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn returned_wrapper_retains_writer_after_manager_drops() {
        use session_store::{Store, WorkerMetadataStore};

        let temp = tempfile::tempdir().unwrap();
        let storage = Arc::new(FeatureExternalStorage::open(temp.path()).unwrap());
        let root = SubWorkerPersistence::root(storage.clone()).unwrap();
        let child = root.ensure_operation("child", "child", config()).unwrap();
        let store = root.child_store(child.id, true).unwrap();
        drop(root);
        drop(storage);
        assert_eq!(
            FeatureExternalStorage::open(temp.path())
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        let session = session_store::new_session_id();
        let segment = session_store::new_segment_id();
        store.create_segment(session, segment, &[]).unwrap();
        store.write(&WorkerMetadata::new("child", None)).unwrap();
        assert_eq!(store.session_id().unwrap(), Some(session));
        drop(store);
        assert!(FeatureExternalStorage::open(temp.path()).is_ok());
    }
}
