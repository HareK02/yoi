//! Parent-owned registry of direct Internal Worker sessions.
//!
//! `SubWorkerSpawn` inserts controllable SubWorker handles, while host services such as
//! compaction insert parent-visible service handles without joining the model-facing
//! List/Send/Stop surface. The SubWorker Feature owns persistence and restoration; Internal
//! children are never Runtime Workers or addressed through sockets. Stopped durable children
//! remain observable by Session without reserving their former control name. Legacy process
//! child records are consumed only to reclaim delegated scope and clear obsolete metadata.
//! Parent registry drop closes all session handles and synchronously returns delegated Write deny
//! rules to the parent scope.

#[cfg(test)]
use std::collections::HashMap;
use std::collections::{BTreeMap, HashSet};
use std::io;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Instant;

use futures_util::FutureExt;
use serde::{Deserialize, Serialize};

use manifest::{Permission, ScopeRule, SharedScope};
use protocol::{Event, InternalWorkerKind, InternalWorkerRef, InternalWorkerSnapshot};
use session_store::{
    LoggedItem, WorkerMetadataStore, WorkerReclaimedChild, WorkerSpawnedChild, WorkerStoreError,
};
use tokio::sync::{Notify, broadcast};
use tracing::warn;
use workdir::WorkdirScopeLeaseSet;

use crate::internal_worker::{InternalWorkerSessionHandle, InternalWorkerVisibility};
use crate::runtime::dir::{RuntimeDir, SpawnedWorkerRecord};
use crate::runtime::worker_allocation;

const STOP_SUMMARY_TOOL_LIMIT: usize = 16;
const STOP_SUMMARY_TOOL_NAME_LIMIT: usize = 64;

#[derive(Clone, Copy)]
enum TerminalObservationFailure {
    CleanupUnconfirmed,
    RetainedUnreadable,
}

impl TerminalObservationFailure {
    fn reason(self) -> &'static str {
        match self {
            Self::CleanupUnconfirmed => {
                "Child execution ended, but descendant or command/scope cleanup remains unconfirmed; cleanup ownership and write fences are preserved and execution remains disabled."
            }
            Self::RetainedUnreadable => {
                "Saved child metadata, Session or history could not be read after execution ended; retained history is unavailable and execution remains disabled."
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SubWorkerFinalOutcome {
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SubWorkerToolCount {
    pub name: String,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SubWorkerChangeStat {
    pub added: u64,
    pub deleted: u64,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SubWorkerStopSummary {
    pub session_id: String,
    pub display_name: String,
    pub outcome: SubWorkerFinalOutcome,
    pub elapsed_ms: u64,
    pub tool_counts: Vec<SubWorkerToolCount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_stat: Option<SubWorkerChangeStat>,
}

type ForwardingTask = (
    tokio::task::AbortHandle,
    futures_util::future::Shared<futures_util::future::BoxFuture<'static, ()>>,
);

#[derive(Clone)]
pub(crate) struct InternalSpawnedWorkerRecord {
    pub(crate) durable_id: Option<uuid::Uuid>,
    pub worker_name: String,
    pub scope_delegated: Vec<ScopeRule>,
    pub workdir_tool_scope: Arc<WorkdirScopeLeaseSet>,
    #[cfg(test)]
    pub installed_tools: Arc<[String]>,
    pub session: InternalWorkerSessionHandle,
    pub child_registry: Arc<SpawnedWorkerRegistry>,
    change_tracker: Option<tools::Tracker>,
    started_at: Instant,
    stop_lock: Arc<tokio::sync::Mutex<()>>,
    scope_reclaimed: Arc<AtomicBool>,
    protocol_terminal: Arc<AtomicBool>,
    forwarding_started: Arc<AtomicBool>,
    forwarding: Arc<Mutex<Option<ForwardingTask>>>,
    published: Arc<super::published::PublishedProtocol>,
}

impl InternalSpawnedWorkerRecord {
    pub(crate) fn new(
        worker_name: String,
        scope_delegated: Vec<ScopeRule>,
        workdir_tool_scope: Arc<WorkdirScopeLeaseSet>,
        #[cfg(test)] installed_tools: Vec<String>,
        session: InternalWorkerSessionHandle,
        child_registry: Arc<SpawnedWorkerRegistry>,
        change_tracker: Option<tools::Tracker>,
    ) -> Self {
        Self {
            durable_id: None,
            worker_name: worker_name.clone(),
            scope_delegated,
            workdir_tool_scope,
            #[cfg(test)]
            installed_tools: installed_tools.into(),
            published: Arc::new(super::published::PublishedProtocol::new(
                &session,
                InternalWorkerRef {
                    session_id: session.session_id_string(),
                    name: worker_name.clone(),
                    parent_session_id: None,
                    kind: InternalWorkerKind::SubWorker,
                },
            )),
            session,
            child_registry,
            change_tracker,
            started_at: Instant::now(),
            stop_lock: Arc::new(tokio::sync::Mutex::new(())),
            scope_reclaimed: Arc::new(AtomicBool::new(false)),
            protocol_terminal: Arc::new(AtomicBool::new(false)),
            forwarding_started: Arc::new(AtomicBool::new(false)),
            forwarding: Arc::new(Mutex::new(None)),
        }
    }

    async fn join_forwarding(&self) {
        let task = self.forwarding.lock().unwrap().clone();
        if let Some((abort, terminated)) = task {
            // Membership is already fenced. This observer owns no remaining
            // publication work, but its source handle still owns the Store.
            abort.abort();
            terminated.await;
        }
    }

    fn stop_summary(&self) -> SubWorkerStopSummary {
        let mut counts = BTreeMap::<String, u64>::new();
        for entry in self.session.entries() {
            if let session_store::LogEntry::AnnotatedAssistantItem {
                entry:
                    session_store::LoggedHistoryEntry {
                        item: LoggedItem::ToolCall { name, .. },
                        ..
                    },
                ..
            } = entry
            {
                let count = counts.entry(bounded_tool_name(&name)).or_default();
                *count = count.saturating_add(1);
            }
        }
        let mut tool_counts = counts
            .into_iter()
            .map(|(name, count)| SubWorkerToolCount { name, count })
            .collect::<Vec<_>>();
        tool_counts.sort_by(|left, right| {
            right
                .count
                .cmp(&left.count)
                .then_with(|| left.name.cmp(&right.name))
        });
        tool_counts.truncate(STOP_SUMMARY_TOOL_LIMIT);

        let change_stat = self.change_tracker.as_ref().and_then(|tracker| {
            let stat = tracker.change_stat();
            (stat.added > 0 || stat.deleted > 0).then(|| SubWorkerChangeStat {
                added: stat.added,
                deleted: stat.deleted,
                source: "tracked_write_edit_tools".to_string(),
            })
        });

        SubWorkerStopSummary {
            session_id: self.session.session_id_string(),
            display_name: self.worker_name.clone(),
            outcome: SubWorkerFinalOutcome::Done,
            elapsed_ms: self
                .started_at
                .elapsed()
                .as_millis()
                .min(u128::from(u64::MAX)) as u64,
            tool_counts,
            change_stat,
        }
    }

    fn claim_scope_reclaim(&self) -> bool {
        !self.scope_reclaimed.swap(true, Ordering::AcqRel)
    }

    fn restore_scope_reclaim(&self) {
        self.scope_reclaimed.store(false, Ordering::Release);
    }

    fn protocol_ref(&self, parent_session_id: Option<String>) -> InternalWorkerRef {
        InternalWorkerRef {
            session_id: self.session.session_id_string(),
            name: self.worker_name.clone(),
            parent_session_id,
            kind: InternalWorkerKind::SubWorker,
        }
    }
}

/// Parent-visible service Internal Worker. Unlike a SubWorker this record has no
/// delegated scope, model-facing control name, or stop-summary authority.
#[derive(Clone)]
pub(crate) struct InternalServiceWorkerRecord {
    pub service_kind: String,
    pub display_name: String,
    pub session: InternalWorkerSessionHandle,
    published: Arc<super::published::PublishedProtocol>,
    protocol_terminal: Arc<AtomicBool>,
    forwarding_started: Arc<AtomicBool>,
}

impl InternalServiceWorkerRecord {
    pub(crate) fn new(
        service_kind: impl Into<String>,
        display_name: impl Into<String>,
        session: InternalWorkerSessionHandle,
    ) -> Self {
        let service_kind = service_kind.into();
        let display_name = display_name.into();
        Self {
            published: Arc::new(super::published::PublishedProtocol::new(
                &session,
                InternalWorkerRef {
                    session_id: session.session_id_string(),
                    name: display_name.clone(),
                    parent_session_id: None,
                    kind: InternalWorkerKind::Service {
                        kind: service_kind.clone(),
                    },
                },
            )),
            service_kind,
            display_name,
            session,
            protocol_terminal: Arc::new(AtomicBool::new(false)),
            forwarding_started: Arc::new(AtomicBool::new(false)),
        }
    }

    fn protocol_ref(&self, parent_session_id: Option<String>) -> InternalWorkerRef {
        InternalWorkerRef {
            session_id: self.session.session_id_string(),
            name: self.display_name.clone(),
            parent_session_id,
            kind: InternalWorkerKind::Service {
                kind: self.service_kind.clone(),
            },
        }
    }
}

pub(crate) struct InternalSpawnReservation {
    registry: Arc<SpawnedWorkerRegistry>,
    worker_name: String,
    committed: bool,
    scope: Option<Arc<workdir::WorkdirScopeLeaseSet>>,
    child: Option<InternalSpawnedWorkerRecord>,
}

impl InternalSpawnReservation {
    pub(crate) fn own_scope(&mut self, scope: Arc<workdir::WorkdirScopeLeaseSet>) {
        self.scope = Some(scope);
    }

    pub(crate) fn own_child(&mut self, child: InternalSpawnedWorkerRecord) {
        self.scope = Some(child.workdir_tool_scope.clone());
        self.child = Some(child);
    }

    pub(crate) async fn rollback(&mut self) -> io::Result<()> {
        let mut failures = Vec::new();
        if let Some(child) = &self.child {
            if let Err(error) = child.session.stop().await {
                failures.push(format!("stop unpublished Internal SubWorker: {error}"));
            }
            if let Err(error) = Box::pin(child.child_registry.shutdown_internal()).await {
                failures.push(format!(
                    "stop unpublished Internal SubWorker descendants: {error}"
                ));
            }
        }
        if let Some(scope) = &self.scope {
            if let Err(error) = scope.close().await {
                failures.push(format!(
                    "close unpublished Internal SubWorker Workdir tools: {error}"
                ));
            }
        }
        self.child = None;
        self.scope = None;
        if failures.is_empty() {
            Ok(())
        } else {
            self.registry
                .internal_spawn_cleanup_failed
                .store(true, Ordering::Release);
            Err(io::Error::other(failures.join("; ")))
        }
    }

    pub(crate) async fn commit(mut self, record: InternalSpawnedWorkerRecord) -> io::Result<()> {
        self.own_child(record.clone());
        let rejection = if record.worker_name != self.worker_name {
            Some(io::Error::new(
                io::ErrorKind::InvalidInput,
                "internal SubWorker reservation name does not match record name",
            ))
        } else {
            match self.registry.internal_records.lock() {
                Ok(mut records) => {
                    if self.registry.internal_shutting_down.load(Ordering::Acquire) {
                        Some(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "internal SubWorker registry is shutting down",
                        ))
                    } else {
                        self.registry
                            .retained_records
                            .lock()
                            .unwrap()
                            .retain(|retained| {
                                retained.session.session_id_string()
                                    != record.session.session_id_string()
                            });
                        records.push(record.clone());
                        None
                    }
                }
                Err(_) => Some(io::Error::other(
                    "internal spawned-worker registry lock poisoned",
                )),
            }
        };
        if let Some(error) = rejection {
            return match self.rollback().await {
                Ok(()) => Err(error),
                Err(cleanup) => Err(io::Error::other(format!("{error}; {cleanup}"))),
            };
        }
        self.child = None;
        self.scope = None;
        self.registry.start_protocol_forwarding(record);
        self.committed = true;
        Ok(())
    }
}

impl Drop for InternalSpawnReservation {
    fn drop(&mut self) {
        if !self.committed && (self.scope.is_some() || self.child.is_some()) {
            // Cancellation transfers the unfinished creation, including its name
            // and pending-spawn count, to cleanup owned by the parent registry.
            let mut cleanup = Self {
                registry: self.registry.clone(),
                worker_name: self.worker_name.clone(),
                committed: false,
                scope: self.scope.take(),
                child: self.child.take(),
            };
            tokio::spawn(async move {
                if let Err(error) = cleanup.rollback().await {
                    tracing::warn!(%error, "cancelled Internal SubWorker creation cleanup failed");
                }
            });
            return;
        }
        if !self.committed {
            if let Ok(mut names) = self.registry.internal_names.lock() {
                names.remove(&self.worker_name);
            }
        }
        self.registry
            .pending_internal_spawns
            .fetch_sub(1, Ordering::AcqRel);
        self.registry.pending_internal_notify.notify_waiters();
    }
}

pub struct SpawnedWorkerRegistry {
    sub_worker_restore: Mutex<std::sync::Weak<crate::spawn::tool::SubWorkerSpawnTool>>,
    persistence:
        Mutex<Option<crate::feature::builtin::sub_worker::persistence::SubWorkerPersistence>>,
    internal_records: std::sync::Mutex<Vec<InternalSpawnedWorkerRecord>>,
    // Observation membership is Session-qualified and never owns a control name.
    retained_records: std::sync::Mutex<Vec<InternalSpawnedWorkerRecord>>,
    // Parent-local projection of known rows without readable Sessions; no actor or history.
    sub_worker_restore_diagnostics:
        Mutex<BTreeMap<uuid::Uuid, protocol::SubWorkerRestoreDiagnostic>>,
    service_records: std::sync::Mutex<Vec<InternalServiceWorkerRecord>>,
    #[cfg(test)]
    fail_service_stops: std::sync::Mutex<HashMap<String, usize>>,
    internal_names: std::sync::Mutex<HashSet<String>>,
    internal_shutting_down: AtomicBool,
    pending_internal_spawns: AtomicUsize,
    pending_internal_notify: Notify,
    internal_spawn_cleanup_failed: AtomicBool,
    parent_scope: Option<SharedScope>,
    bash_output: Mutex<tools::bash_output::BashOutputView>,
    parent_protocol: Mutex<Option<(broadcast::Sender<Event>, String)>>,
    protocol_publish_lock: Arc<Mutex<()>>,
}

pub struct SpawnedWorkerRegistryLoad {
    pub registry: Arc<SpawnedWorkerRegistry>,
    /// True when obsolete process-child metadata was consumed and cleared.
    pub reclaimed_unreachable: bool,
}

/// Read-only restore preparation using the registry that will be published by the Host.
/// The Host must retain its lifecycle exclusion from preparation through application;
/// the metadata reread detects source drift, but is not an atomic store transaction.
/// Dropping an unapplied plan does not reclaim legacy child state.
pub(crate) struct PreparedSpawnedWorkerRegistryLoad<St> {
    pub(crate) registry: Arc<SpawnedWorkerRegistry>,
    /// Projected outcome, not evidence that reclamation has already happened.
    pub(crate) reclaimed_unreachable: bool,
    runtime_dir: Arc<RuntimeDir>,
    store: St,
    worker_name: String,
    parent_scope: Option<SharedScope>,
    persisted_children: Vec<WorkerSpawnedChild>,
    valid_records: Vec<SpawnedWorkerRecord>,
    legacy_projection_exists: bool,
}

impl<St> PreparedSpawnedWorkerRegistryLoad<St>
where
    St: WorkerMetadataStore + Clone + Send + Sync + 'static,
{
    /// Apply only after all other fallible tool initialization, before socket publication.
    /// Effects retain their original order: projection, canonical reclaim history, then
    /// allocation/scope. An error may follow committed effects; no rollback is attempted.
    pub(crate) async fn apply(&mut self) -> io::Result<SpawnedWorkerRegistryLoad> {
        let metadata = self
            .store
            .read_by_name(&self.worker_name)
            .map_err(store_error_to_io)?;
        let reclaimed: Vec<_> = self
            .persisted_children
            .iter()
            .map(reclaimed_child_from_metadata)
            .collect();
        // A prior apply may have committed the canonical reclaim and then failed
        // in allocation/scope cleanup. Under the host's same lifecycle lock,
        // confirm its exact retained facts rather than appending them again.
        let already_reclaimed = !reclaimed.is_empty()
            && metadata.as_ref().is_some_and(|metadata| {
                metadata.spawned_children.is_empty()
                    && metadata.reclaimed_children.ends_with(&reclaimed)
            });
        if !already_reclaimed
            && metadata
                .as_ref()
                .map(|metadata| metadata.spawned_children.as_slice())
                .unwrap_or_default()
                != self.persisted_children.as_slice()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "spawned-child metadata changed after registry preparation",
            ));
        }

        // Runtime projection is migration input only; the normal Internal registry is never
        // materialized into spawned_workers.json. Only existence was captured, not its contents.
        if !self.persisted_children.is_empty() || self.legacy_projection_exists {
            self.runtime_dir.write_spawned_workers(&[]).await?;
        }
        if !reclaimed.is_empty() && !already_reclaimed {
            self.store
                .reclaim_spawned_children(&self.worker_name, reclaimed)
                .map_err(store_error_to_io)?;
        }
        for record in &self.valid_records {
            reclaim_record(&self.worker_name, self.parent_scope.as_ref(), record)?;
        }

        let reclaimed_unreachable = self.reclaimed_unreachable;
        self.reclaimed_unreachable = false;
        Ok(SpawnedWorkerRegistryLoad {
            registry: self.registry.clone(),
            reclaimed_unreachable,
        })
    }
}

impl SpawnedWorkerRegistry {
    pub(crate) fn bind_sub_worker_restore(
        &self,
        tool: &Arc<crate::spawn::tool::SubWorkerSpawnTool>,
    ) {
        *self
            .sub_worker_restore
            .lock()
            .expect("SubWorker restore binding poisoned") = Arc::downgrade(tool);
    }

    pub(crate) async fn restore_sub_workers_before_publication(&self) -> std::io::Result<()> {
        let tool = self
            .sub_worker_restore
            .lock()
            .expect("SubWorker restore binding poisoned")
            .upgrade();
        if let Some(tool) = tool {
            tool.restore_children()
                .await
                .map_err(std::io::Error::other)?;
        }
        Ok(())
    }

    pub(crate) fn bind_persistence(
        &self,
        persistence: crate::feature::builtin::sub_worker::persistence::SubWorkerPersistence,
    ) {
        *self
            .persistence
            .lock()
            .expect("SubWorker persistence lock poisoned") = Some(persistence);
    }

    pub(crate) fn persistence(
        &self,
    ) -> Option<crate::feature::builtin::sub_worker::persistence::SubWorkerPersistence> {
        self.persistence
            .lock()
            .expect("SubWorker persistence lock poisoned")
            .clone()
    }

    pub(crate) fn bash_output(&self) -> tools::bash_output::BashOutputView {
        self.bash_output.lock().unwrap().clone()
    }

    pub(crate) fn inherit_bash_output(&self, view: tools::bash_output::BashOutputView) {
        *self.bash_output.lock().unwrap() = view;
    }

    pub(crate) fn new_for_internal_services() -> Arc<Self> {
        Arc::new(Self {
            sub_worker_restore: Mutex::new(std::sync::Weak::new()),
            persistence: Mutex::new(None),
            internal_records: std::sync::Mutex::new(Vec::new()),
            retained_records: std::sync::Mutex::new(Vec::new()),
            sub_worker_restore_diagnostics: Mutex::new(BTreeMap::new()),
            service_records: std::sync::Mutex::new(Vec::new()),
            #[cfg(test)]
            fail_service_stops: std::sync::Mutex::new(HashMap::new()),
            internal_names: std::sync::Mutex::new(HashSet::new()),
            internal_shutting_down: AtomicBool::new(false),
            pending_internal_spawns: AtomicUsize::new(0),
            pending_internal_notify: Notify::new(),
            internal_spawn_cleanup_failed: AtomicBool::new(false),
            parent_scope: None,
            bash_output: Mutex::new(tools::bash_output::BashOutputView::new()),
            parent_protocol: Mutex::new(None),
            protocol_publish_lock: Arc::new(Mutex::new(())),
        })
    }

    /// Empty registry used by tests and non-spawning projections.
    pub fn new(_runtime_dir: Arc<RuntimeDir>) -> Arc<Self> {
        Arc::new(Self {
            sub_worker_restore: Mutex::new(std::sync::Weak::new()),
            persistence: Mutex::new(None),
            internal_records: std::sync::Mutex::new(Vec::new()),
            retained_records: std::sync::Mutex::new(Vec::new()),
            sub_worker_restore_diagnostics: Mutex::new(BTreeMap::new()),
            service_records: std::sync::Mutex::new(Vec::new()),
            #[cfg(test)]
            fail_service_stops: std::sync::Mutex::new(HashMap::new()),
            internal_names: std::sync::Mutex::new(HashSet::new()),
            internal_shutting_down: AtomicBool::new(false),
            pending_internal_spawns: AtomicUsize::new(0),
            pending_internal_notify: Notify::new(),
            internal_spawn_cleanup_failed: AtomicBool::new(false),
            parent_scope: None,
            bash_output: Mutex::new(tools::bash_output::BashOutputView::new()),
            parent_protocol: Mutex::new(None),
            protocol_publish_lock: Arc::new(Mutex::new(())),
        })
    }

    pub(crate) fn new_internal(_parent_name: String, parent_scope: SharedScope) -> Arc<Self> {
        Arc::new(Self {
            sub_worker_restore: Mutex::new(std::sync::Weak::new()),
            persistence: Mutex::new(None),
            internal_records: std::sync::Mutex::new(Vec::new()),
            retained_records: std::sync::Mutex::new(Vec::new()),
            sub_worker_restore_diagnostics: Mutex::new(BTreeMap::new()),
            service_records: std::sync::Mutex::new(Vec::new()),
            #[cfg(test)]
            fail_service_stops: std::sync::Mutex::new(HashMap::new()),
            internal_names: std::sync::Mutex::new(HashSet::new()),
            internal_shutting_down: AtomicBool::new(false),
            pending_internal_spawns: AtomicUsize::new(0),
            pending_internal_notify: Notify::new(),
            internal_spawn_cleanup_failed: AtomicBool::new(false),
            parent_scope: Some(parent_scope),
            bash_output: Mutex::new(tools::bash_output::BashOutputView::new()),
            parent_protocol: Mutex::new(None),
            protocol_publish_lock: Arc::new(Mutex::new(())),
        })
    }

    pub async fn load_from_worker_state<St>(
        runtime_dir: Arc<RuntimeDir>,
        store: St,
        worker_name: String,
    ) -> io::Result<Arc<Self>>
    where
        St: WorkerMetadataStore + Clone + Send + Sync + 'static,
    {
        Ok(
            Self::load_from_worker_state_with_reclaim(runtime_dir, store, worker_name, None)
                .await?
                .registry,
        )
    }

    /// Clear obsolete process-child state instead of attempting socket reconnection.
    pub async fn load_from_worker_state_with_reclaim<St>(
        runtime_dir: Arc<RuntimeDir>,
        store: St,
        worker_name: String,
        parent_scope: Option<SharedScope>,
    ) -> io::Result<SpawnedWorkerRegistryLoad>
    where
        St: WorkerMetadataStore + Clone + Send + Sync + 'static,
    {
        Self::prepare_from_worker_state_with_reclaim(runtime_dir, store, worker_name, parent_scope)?
            .apply()
            .await
    }

    /// Capture legacy child facts without starting children or changing metadata,
    /// projection, allocation, or scope. Tool initialization must clone this registry,
    /// not construct a replacement, and defer reclamation to the owned plan's `apply`.
    pub(crate) fn prepare_from_worker_state_with_reclaim<St>(
        runtime_dir: Arc<RuntimeDir>,
        store: St,
        worker_name: String,
        parent_scope: Option<SharedScope>,
    ) -> io::Result<PreparedSpawnedWorkerRegistryLoad<St>>
    where
        St: WorkerMetadataStore + Clone + Send + Sync + 'static,
    {
        let metadata = store
            .read_by_name(&worker_name)
            .map_err(store_error_to_io)?;
        let persisted_children = metadata
            .as_ref()
            .map(|metadata| metadata.spawned_children.clone())
            .unwrap_or_default();
        let mut valid_records = Vec::new();
        for child in &persisted_children {
            match record_from_worker_state(child) {
                Ok(record) => {
                    warn!(
                        worker = %record.worker_name,
                        "captured legacy persisted process SubWorker for reclamation during Internal session restore"
                    );
                    valid_records.push(record);
                }
                Err(error) => warn!(
                    error = %error,
                    worker = %child.worker_name,
                    "captured corrupt legacy persisted process SubWorker record for clearing"
                ),
            }
        }

        let legacy_projection_exists = runtime_dir.path().join("spawned_workers.json").exists();
        let registry = match &parent_scope {
            Some(scope) => Self::new_internal(worker_name.clone(), scope.clone()),
            None => Self::new(runtime_dir.clone()),
        };
        Ok(PreparedSpawnedWorkerRegistryLoad {
            registry,
            reclaimed_unreachable: !persisted_children.is_empty(),
            runtime_dir,
            store,
            worker_name,
            parent_scope,
            persisted_children,
            valid_records,
            legacy_projection_exists,
        })
    }

    pub(crate) fn reserve_internal_name(
        self: &Arc<Self>,
        worker_name: String,
    ) -> io::Result<InternalSpawnReservation> {
        let records = self
            .internal_records
            .lock()
            .map_err(|_| io::Error::other("internal Worker registry lock poisoned"))?;
        if self.internal_shutting_down.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "internal SubWorker registry is shutting down",
            ));
        }
        let mut names = self
            .internal_names
            .lock()
            .map_err(|_| io::Error::other("internal SubWorker name registry lock poisoned"))?;
        if !names.insert(worker_name.clone()) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("spawned worker `{worker_name}` is already registered"),
            ));
        }
        self.pending_internal_spawns.fetch_add(1, Ordering::AcqRel);
        drop(names);
        drop(records);
        Ok(InternalSpawnReservation {
            registry: Arc::clone(self),
            worker_name,
            committed: false,
            scope: None,
            child: None,
        })
    }

    /// Parent snapshot capture/subscription and child publication share this gate.
    pub(crate) fn protocol_snapshot_publish_guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.protocol_publish_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub(crate) fn attach_parent_protocol(
        &self,
        working_event_tx: broadcast::Sender<Event>,
        parent_session_id: String,
    ) {
        *self.parent_protocol.lock().unwrap() = Some((working_event_tx, parent_session_id));
        for record in self.internal_records.lock().unwrap().clone() {
            self.start_protocol_forwarding(record);
        }
        for record in self.service_records.lock().unwrap().clone() {
            self.start_service_protocol_forwarding(record);
        }
    }

    /// Register a parent-visible service Internal Worker before its first turn.
    pub(crate) fn attach_service(
        &self,
        record: InternalServiceWorkerRecord,
    ) -> io::Result<InternalWorkerRef> {
        let parent_session_id = self
            .parent_protocol
            .lock()
            .unwrap()
            .as_ref()
            .map(|(_, id)| id.clone());
        let worker_ref = record.protocol_ref(parent_session_id);
        let session_id = record.session.session_id_string();
        let mut records = self
            .service_records
            .lock()
            .map_err(|_| io::Error::other("internal service-worker registry lock poisoned"))?;
        if records
            .iter()
            .any(|candidate| candidate.session.session_id_string() == session_id)
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "internal service Worker is already registered",
            ));
        }
        records.push(record.clone());
        drop(records);
        self.start_service_protocol_forwarding(record);
        Ok(worker_ref)
    }

    #[cfg(test)]
    pub(crate) fn install_service_for_test(
        &self,
    ) -> (String, tokio::sync::broadcast::Sender<protocol::Event>) {
        let (session, status_tx) = crate::internal_worker::test_internal_worker_session(
            crate::internal_worker::InternalWorkerVisibility::ServicePrivate,
        );
        let session_id = session.session_id_string();
        self.service_records
            .lock()
            .unwrap()
            .push(InternalServiceWorkerRecord::new(
                "test-service",
                "test-service",
                session,
            ));
        (session_id, status_tx)
    }

    #[cfg(test)]
    pub(crate) fn has_service_for_test(&self, session_id: &str) -> bool {
        self.service_records
            .lock()
            .unwrap()
            .iter()
            .any(|record| record.session.session_id_string() == session_id)
    }

    #[cfg(test)]
    pub(crate) fn fail_service_stops_for_test(&self, session_id: &str, count: usize) {
        self.fail_service_stops
            .lock()
            .unwrap()
            .insert(session_id.to_owned(), count);
    }

    pub(crate) async fn stop_service(&self, session_id: &str) -> io::Result<bool> {
        #[cfg(test)]
        {
            let mut failures = self.fail_service_stops.lock().unwrap();
            if let Some(remaining) = failures.get_mut(session_id) {
                if *remaining > 0 {
                    *remaining -= 1;
                    return Err(io::Error::other("injected service stop failure"));
                }
            }
        }
        let record = self
            .service_records
            .lock()
            .map_err(|_| io::Error::other("internal service-worker registry lock poisoned"))?
            .iter()
            .find(|record| record.session.session_id_string() == session_id)
            .cloned();
        let Some(record) = record else {
            return Ok(false);
        };
        record
            .session
            .stop()
            .await
            .map_err(|error| io::Error::other(error.to_string()))?;
        self.remove_service(session_id)
    }

    /// Remove one service Worker and emit the terminal projection fence.
    pub(crate) fn remove_service(&self, session_id: &str) -> io::Result<bool> {
        let publication_guard = self.protocol_snapshot_publish_guard();
        let removed = {
            let mut records = self
                .service_records
                .lock()
                .map_err(|_| io::Error::other("internal service-worker registry lock poisoned"))?;
            records
                .iter()
                .position(|record| record.session.session_id_string() == session_id)
                .map(|index| records.remove(index))
        };
        if let Some(record) = removed {
            self.publish_service_removal(&publication_guard, &record);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn start_service_protocol_forwarding(&self, record: InternalServiceWorkerRecord) {
        if record.session.visibility() != InternalWorkerVisibility::ParentClient
            || record.forwarding_started.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let Some((parent_tx, parent_session_id)) = self.parent_protocol.lock().unwrap().clone()
        else {
            record.forwarding_started.store(false, Ordering::Release);
            return;
        };
        let worker = record.protocol_ref(Some(parent_session_id));
        let protocol_emit_lock = self.protocol_publish_lock.clone();
        let protocol_terminal = record.protocol_terminal.clone();
        let mut child_rx = record
            .published
            .events
            .lock()
            .unwrap()
            .take()
            .expect("forwarding starts once");
        let published = record.published.clone();
        let source = record.session.clone();
        publish_initial_internal_snapshot(
            &parent_tx,
            &worker,
            &protocol_emit_lock,
            &protocol_terminal,
            &published,
        );
        tokio::spawn(async move {
            loop {
                match child_rx.recv().await {
                    Ok(event) => {
                        let shutdown = matches!(event, Event::Shutdown);
                        let _emit_guard = protocol_emit_lock
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        if protocol_terminal.load(Ordering::Acquire) {
                            break;
                        }
                        super::published::apply(
                            &mut published.snapshot.lock().unwrap(),
                            &event,
                            &source,
                        );
                        let _ = parent_tx.send(Event::InternalWorker {
                            worker: worker.clone(),
                            event: Box::new(event),
                        });
                        if shutdown {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        let _emit_guard = protocol_emit_lock
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        if protocol_terminal.load(Ordering::Acquire) {
                            break;
                        }
                        let error = format!(
                            "internal Worker output lagged by {skipped} events; published projection is incomplete; stop and recreate the session"
                        );
                        {
                            let mut snapshot = published.snapshot.lock().unwrap();
                            snapshot.snapshot.error = Some(error);
                            super::published::invalidate(&mut snapshot);
                        }
                        let _ = parent_tx.send(Event::InternalWorkerObservationUnavailable {
                            worker: worker.clone(),
                        });
                        let _ = parent_tx.send(Event::InternalWorker {
                            worker: worker.clone(),
                            event: Box::new(Event::Error {
                                code: protocol::ErrorCode::Internal,
                                message: format!(
                                    "internal Worker output lagged by {skipped} events; published projection is incomplete; stop and recreate the session"
                                ),
                            }),
                        });
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        let _emit_guard = protocol_emit_lock
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        if !protocol_terminal.load(Ordering::Acquire) {
                            super::published::invalidate(&mut published.snapshot.lock().unwrap());
                            let _ = parent_tx.send(Event::InternalWorkerObservationUnavailable {
                                worker: worker.clone(),
                            });
                        }
                        break;
                    }
                }
            }
        });
    }

    fn start_protocol_forwarding(&self, record: InternalSpawnedWorkerRecord) {
        if record.session.visibility() != InternalWorkerVisibility::ParentClient
            || record.forwarding_started.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let Some((parent_tx, parent_session_id)) = self.parent_protocol.lock().unwrap().clone()
        else {
            record.forwarding_started.store(false, Ordering::Release);
            return;
        };
        let mut forwarding = record.forwarding.lock().unwrap();
        if record.protocol_terminal.load(Ordering::Acquire) {
            return;
        }
        let worker = record.protocol_ref(Some(parent_session_id));
        let protocol_emit_lock = self.protocol_publish_lock.clone();
        let protocol_terminal = record.protocol_terminal.clone();
        let mut child_rx = record
            .published
            .events
            .lock()
            .unwrap()
            .take()
            .expect("forwarding starts once");
        let published = record.published.clone();
        let source = record.session.clone();
        publish_initial_internal_snapshot(
            &parent_tx,
            &worker,
            &protocol_emit_lock,
            &protocol_terminal,
            &published,
        );
        let defer_terminal = record.durable_id.is_some();
        let task = tokio::spawn(async move {
            loop {
                match child_rx.recv().await {
                    Ok(event) => {
                        let shutdown = matches!(event, Event::Shutdown);
                        // Durable terminal publication belongs to confirmed
                        // registry cleanup: freeze descendant history before
                        // closing the ancestor's observation fence.
                        if shutdown && defer_terminal {
                            break;
                        }
                        let _emit_guard = protocol_emit_lock
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        if protocol_terminal.load(Ordering::Acquire) {
                            break;
                        }
                        super::published::apply(
                            &mut published.snapshot.lock().unwrap(),
                            &event,
                            &source,
                        );
                        let _ = parent_tx.send(Event::InternalWorker {
                            worker: worker.clone(),
                            event: Box::new(event),
                        });
                        if shutdown {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        let _emit_guard = protocol_emit_lock
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        if protocol_terminal.load(Ordering::Acquire) {
                            break;
                        }
                        let error = format!(
                            "internal Worker output lagged by {skipped} events; published projection is incomplete; stop and recreate the session"
                        );
                        {
                            let mut snapshot = published.snapshot.lock().unwrap();
                            snapshot.snapshot.error = Some(error);
                            super::published::invalidate(&mut snapshot);
                        }
                        let _ = parent_tx.send(Event::InternalWorkerObservationUnavailable {
                            worker: worker.clone(),
                        });
                        let _ = parent_tx.send(Event::InternalWorker {
                            worker: worker.clone(),
                            event: Box::new(Event::Error {
                                code: protocol::ErrorCode::Internal,
                                message: format!(
                                    "internal Worker output lagged by {skipped} events; published projection is incomplete; stop and recreate the session"
                                ),
                            }),
                        });
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        let _emit_guard = protocol_emit_lock
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        if !protocol_terminal.load(Ordering::Acquire) {
                            super::published::invalidate(&mut published.snapshot.lock().unwrap());
                            let _ = parent_tx.send(Event::InternalWorkerObservationUnavailable {
                                worker: worker.clone(),
                            });
                        }
                        break;
                    }
                }
            }
        });
        let abort = task.abort_handle();
        *forwarding = Some((
            abort,
            async move {
                let _ = task.await;
            }
            .boxed()
            .shared(),
        ));
    }

    pub(crate) fn session_attachment(
        &self,
        session_id: &str,
        attachment_id: &str,
        max_attachment_bytes: u64,
    ) -> Option<
        Result<
            session_store::RetainedSessionAttachment,
            session_store::RetainedAttachmentReadError,
        >,
    > {
        let internal_session = self
            .list_observable_internal()
            .into_iter()
            .find(|record| {
                record.session.visibility() == InternalWorkerVisibility::ParentClient
                    && record.session.session_id_string() == session_id
            })
            .map(|record| record.session);
        let session = internal_session.or_else(|| {
            self.service_records
                .lock()
                .ok()?
                .iter()
                .find(|record| {
                    record.session.visibility() == InternalWorkerVisibility::ParentClient
                        && record.session.session_id_string() == session_id
                })
                .map(|record| record.session.clone())
        })?;
        Some(session.session_attachment(attachment_id, max_attachment_bytes))
    }

    pub(crate) fn record_sub_worker_restore_diagnostic(
        &self,
        id: uuid::Uuid,
        name: &str,
        error: &str,
    ) {
        self.sub_worker_restore_diagnostics.lock().unwrap().insert(
            id,
            protocol::SubWorkerRestoreDiagnostic {
                child_id: id.to_string(),
                name: name.to_owned(),
                error: error.to_owned(),
            },
        );
    }

    pub(crate) fn clear_sub_worker_restore_diagnostic(&self, id: uuid::Uuid) {
        self.sub_worker_restore_diagnostics
            .lock()
            .unwrap()
            .remove(&id);
    }

    pub(crate) fn sub_worker_restore_diagnostics(
        &self,
    ) -> Vec<protocol::SubWorkerRestoreDiagnostic> {
        self.sub_worker_restore_diagnostics
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect()
    }

    pub(crate) fn internal_worker_snapshots(&self) -> Vec<InternalWorkerSnapshot> {
        let parent_session_id = self
            .parent_protocol
            .lock()
            .unwrap()
            .as_ref()
            .map(|(_, id)| id.clone());
        let mut snapshots = self
            .list_observable_internal()
            .into_iter()
            .filter(|record| record.session.visibility() == InternalWorkerVisibility::ParentClient)
            .map(|record| {
                let mut snapshot = record.published.snapshot.lock().unwrap().snapshot.clone();
                snapshot.worker.parent_session_id = parent_session_id.clone();
                snapshot
            })
            .collect::<Vec<_>>();
        snapshots.extend(
            self.service_records
                .lock()
                .unwrap()
                .iter()
                .filter(|record| {
                    record.session.visibility() == InternalWorkerVisibility::ParentClient
                })
                .map(|record| {
                    let mut snapshot = record.published.snapshot.lock().unwrap().snapshot.clone();
                    snapshot.worker.parent_session_id = parent_session_id.clone();
                    snapshot
                }),
        );
        snapshots
    }

    pub(crate) fn get_internal(&self, worker_name: &str) -> Option<InternalSpawnedWorkerRecord> {
        self.internal_records
            .lock()
            .ok()?
            .iter()
            .find(|record| record.worker_name == worker_name)
            .cloned()
    }

    pub(crate) fn list_internal(&self) -> Vec<InternalSpawnedWorkerRecord> {
        self.internal_records
            .lock()
            .map(|records| records.clone())
            .unwrap_or_default()
    }

    pub(crate) fn list_observable_internal(&self) -> Vec<InternalSpawnedWorkerRecord> {
        let mut records = self.list_internal();
        records.extend(self.retained_records.lock().unwrap().iter().cloned());
        records
    }

    pub(crate) fn get_internal_observation(
        &self,
        name: &str,
        session_id: &str,
    ) -> Option<InternalSpawnedWorkerRecord> {
        self.list_observable_internal().into_iter().find(|record| {
            record.worker_name == name && record.session.session_id_string() == session_id
        })
    }

    pub(crate) fn retain_internal_observation(&self, record: InternalSpawnedWorkerRecord) {
        let _publication_guard = self.protocol_snapshot_publish_guard();
        self.retain_internal_observation_locked(record);
    }

    fn retain_internal_observation_locked(&self, record: InternalSpawnedWorkerRecord) {
        let mut records = self.retained_records.lock().unwrap();
        if records.iter().any(|candidate| {
            candidate.session.session_id_string() == record.session.session_id_string()
        }) {
            return;
        }
        records.push(record.clone());
        drop(records);
        if let Some((parent_tx, parent_session_id)) = self.parent_protocol.lock().unwrap().clone() {
            // The caller already holds the publication gate. There is no actor
            // to subscribe or start, only a frozen committed observation.
            let mut snapshot = record.published.snapshot.lock().unwrap().snapshot.clone();
            snapshot.worker.parent_session_id = Some(parent_session_id);
            for event in retained_terminal_events(&snapshot) {
                let _ = parent_tx.send(Event::InternalWorker {
                    worker: snapshot.worker.clone(),
                    event: Box::new(event),
                });
            }
        }
    }

    fn reclaim_record_scope(&self, record: &InternalSpawnedWorkerRecord) -> io::Result<bool> {
        if !record.claim_scope_reclaim() {
            return Ok(false);
        }
        record.workdir_tool_scope.revoke();
        let result = if let Some(parent_scope) = &self.parent_scope {
            parent_scope
                .update(|current| current.with_removed_deny_rules(delegated_write_rules(record)))
                .map(|_| true)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
        } else {
            Ok(true)
        };
        if result.is_err() {
            record.restore_scope_reclaim();
        }
        result
    }

    pub(crate) async fn close_internal_scope(
        &self,
        name: &str,
        session_id: &str,
    ) -> io::Result<bool> {
        let Some(record) = self.get_internal(name) else {
            return Ok(false);
        };
        if record.session.session_id_string() != session_id {
            return Ok(false);
        }
        let _stop_guard = record.stop_lock.lock().await;
        if !self
            .get_internal(name)
            .is_some_and(|current| Arc::ptr_eq(&current.published, &record.published))
        {
            return Ok(false);
        }
        // Drain the ancestor's paired stream through its terminal event before
        // fencing it. Every admitted descendant's initial publication precedes
        // that terminal; cleanup must not turn those identities into removals.
        let forwarding = record.forwarding.lock().unwrap().clone();
        if let Some((_, terminated)) = forwarding {
            terminated.await;
        }
        {
            let _publication_guard = self.protocol_snapshot_publish_guard();
            record.protocol_terminal.store(true, Ordering::Release);
        }
        let reclaimed = self.cleanup_record_scope(&record).await?;
        if let (Some(persistence), Some(id)) = (self.persistence(), record.durable_id) {
            let mut retained = super::retained::child(
                &persistence.retained_view(),
                id,
                record.session.protocol_snapshot().error,
            )
            .inspect_err(|_| {
                self.publish_terminal_unavailable(
                    &record,
                    TerminalObservationFailure::RetainedUnreadable,
                )
            })?;
            retained.stop_lock = record.stop_lock.clone();
            let _publication_guard = self.protocol_snapshot_publish_guard();
            let mut records = self.internal_records.lock().unwrap();
            if !self.internal_shutting_down.load(Ordering::Acquire) {
                if let Some(slot) = records
                    .iter_mut()
                    .find(|current| Arc::ptr_eq(&current.published, &record.published))
                {
                    *slot = retained.clone();
                    self.clear_sub_worker_restore_diagnostic(id);
                    drop(records);
                    if let Some((parent_tx, parent_id)) =
                        self.parent_protocol.lock().unwrap().clone()
                    {
                        let worker = retained.protocol_ref(Some(parent_id));
                        let snapshot = retained.published.snapshot.lock().unwrap().snapshot.clone();
                        for event in retained_terminal_events(&snapshot) {
                            let _ = parent_tx.send(Event::InternalWorker {
                                worker: worker.clone(),
                                event: Box::new(event),
                            });
                        }
                    }
                }
            }
        }
        Ok(reclaimed)
    }

    async fn cleanup_record_scope(&self, record: &InternalSpawnedWorkerRecord) -> io::Result<bool> {
        let result = async {
            Box::pin(record.child_registry.shutdown_internal()).await?;
            record
                .workdir_tool_scope
                .close()
                .await
                .map_err(|error| io::Error::other(error.to_string()))?;
            self.reclaim_record_scope(record)
        }
        .await;
        result.inspect_err(|_| {
            self.publish_terminal_unavailable(
                record,
                TerminalObservationFailure::CleanupUnconfirmed,
            );
        })
    }

    fn publish_terminal_unavailable(
        &self,
        record: &InternalSpawnedWorkerRecord,
        failure: TerminalObservationFailure,
    ) {
        let _publication_guard = self.protocol_snapshot_publish_guard();
        if !self
            .get_internal(&record.worker_name)
            .is_some_and(|current| Arc::ptr_eq(&current.published, &record.published))
        {
            return;
        }
        let reason = failure.reason();
        if let Some(id) = record.durable_id {
            self.record_sub_worker_restore_diagnostic(id, &record.worker_name, reason);
        }
        record.protocol_terminal.store(true, Ordering::Release);
        let events = [
            Event::Error {
                code: protocol::ErrorCode::Internal,
                message: reason.into(),
            },
            Event::Shutdown,
        ];
        {
            let mut published = record.published.snapshot.lock().unwrap();
            for event in &events {
                super::published::apply(&mut published, event, &record.session);
            }
        }
        if let Some((parent_tx, parent_id)) = self.parent_protocol.lock().unwrap().clone() {
            let worker = record.protocol_ref(Some(parent_id));
            for event in events {
                let _ = parent_tx.send(Event::InternalWorker {
                    worker: worker.clone(),
                    event: Box::new(event),
                });
            }
            let _ = parent_tx.send(Event::InternalWorkerObservationUnavailable { worker });
        }
    }

    pub(crate) async fn shutdown_internal(&self) -> io::Result<()> {
        let names = {
            let records = self
                .internal_records
                .lock()
                .map_err(|_| io::Error::other("internal Worker registry lock poisoned"))?;
            self.internal_shutting_down.store(true, Ordering::Release);
            records
                .iter()
                .map(|record| record.worker_name.clone())
                .collect::<Vec<_>>()
        };
        loop {
            let notified = self.pending_internal_notify.notified();
            if self.pending_internal_spawns.load(Ordering::Acquire) == 0 {
                break;
            }
            notified.await;
        }
        let mut first_error = None;
        for name in names {
            if let Err(error) = self.remove_internal_impl(&name, None, false).await {
                first_error.get_or_insert(error);
            }
        }
        if first_error.is_none() && self.internal_spawn_cleanup_failed.load(Ordering::Acquire) {
            first_error = Some(io::Error::other(
                "an in-flight Internal SubWorker failed cleanup during shutdown",
            ));
        }
        // Retained observations own Store readers, not actors or name leases.
        // Drop them with the parent generation so the namespace writer can reopen.
        self.retained_records.lock().unwrap().clear();
        let output = self.bash_output();
        if !output.is_root() {
            output.revoke();
        }
        first_error.map_or(Ok(()), Err)
    }

    pub(crate) fn reopen_internal(&self) {
        self.internal_shutting_down.store(false, Ordering::Release);
        self.internal_spawn_cleanup_failed
            .store(false, Ordering::Release);
    }

    /// Stop one direct Internal SubWorker and release its control name and scope.
    ///
    /// The child actor must acknowledge its stop before control membership is removed.
    /// Durable explicit stops retain Session-qualified history; other removals publish
    /// `InternalWorkerRemoved` as the terminal fence. Callers only receive `Done`
    /// after all authoritative cleanup succeeds.
    pub(crate) async fn remove_internal(
        &self,
        worker_name: &str,
    ) -> io::Result<Option<SubWorkerStopSummary>> {
        self.remove_internal_impl(worker_name, None, true).await
    }

    pub(crate) async fn remove_internal_exact(
        &self,
        worker_name: &str,
        session_id: &str,
    ) -> io::Result<Option<SubWorkerStopSummary>> {
        self.remove_internal_impl(worker_name, Some(session_id), true)
            .await
    }

    async fn remove_internal_impl(
        &self,
        worker_name: &str,
        expected_session_id: Option<&str>,
        explicit_stop: bool,
    ) -> io::Result<Option<SubWorkerStopSummary>> {
        let Some(record) = self.get_internal(worker_name) else {
            return Ok(None);
        };
        if expected_session_id
            .is_some_and(|expected| record.session.session_id_string() != expected)
        {
            return Ok(None);
        }
        let _stop_guard = record.stop_lock.lock().await;
        let still_registered = self.get_internal(worker_name).is_some_and(|current| {
            current.session.session_id_string() == record.session.session_id_string()
        });
        if !still_registered {
            return Ok(None);
        }
        if explicit_stop {
            if let (Some(persistence), Some(id)) = (self.persistence(), record.durable_id) {
                persistence.request_stop(id)?;
            }
        }

        record
            .session
            .stop()
            .await
            .map_err(|error| io::Error::other(error.to_string()))?;
        self.cleanup_record_scope(&record).await?;
        let summary = record.stop_summary();
        let retained = if explicit_stop {
            if let Some(id) = record.durable_id {
                let persistence = self
                    .persistence()
                    .ok_or_else(|| io::Error::other("durable SubWorker owner is unavailable"))?;
                Some(
                    super::retained::child(&persistence.retained_view(), id, None).inspect_err(
                        |_| {
                            self.publish_terminal_unavailable(
                                &record,
                                TerminalObservationFailure::RetainedUnreadable,
                            )
                        },
                    )?,
                )
            } else {
                None
            }
        } else {
            None
        };
        // Membership removal and its terminal event are one publication boundary.
        let removed = {
            let publication_guard = self.protocol_snapshot_publish_guard();
            let removed = {
                let mut records = self.internal_records.lock().map_err(|_| {
                    io::Error::other("internal spawned-worker registry lock poisoned")
                })?;
                let mut names = self.internal_names.lock().map_err(|_| {
                    io::Error::other("internal SubWorker name registry lock poisoned")
                })?;
                let removed = records
                    .iter()
                    .position(|candidate| {
                        candidate.worker_name == worker_name
                            && candidate.session.session_id_string()
                                == record.session.session_id_string()
                    })
                    .map(|index| records.remove(index));
                if removed.is_some() {
                    names.remove(worker_name);
                }
                removed
            };
            if removed.is_some() {
                if let Some(retained) = retained {
                    // Fence the former live publisher before publishing the
                    // complete stopped tree, reconstructed with no execution leases.
                    record.protocol_terminal.store(true, Ordering::Release);
                    if let Some(id) = record.durable_id {
                        self.clear_sub_worker_restore_diagnostic(id);
                    }
                    self.retain_internal_observation_locked(retained);
                } else {
                    self.publish_internal_removal(&publication_guard, &record);
                }
            }
            removed
        };
        record.join_forwarding().await;
        Ok(removed.map(|_| summary))
    }

    fn publish_internal_removal(
        &self,
        _guard: &std::sync::MutexGuard<'_, ()>,
        record: &InternalSpawnedWorkerRecord,
    ) {
        if record.session.visibility() != InternalWorkerVisibility::ParentClient {
            return;
        }
        let Some((parent_tx, parent_session_id)) = self.parent_protocol.lock().unwrap().clone()
        else {
            return;
        };
        record.protocol_terminal.store(true, Ordering::Release);
        let _ = parent_tx.send(Event::InternalWorkerRemoved {
            worker: record.protocol_ref(Some(parent_session_id)),
        });
    }

    fn publish_service_removal(
        &self,
        _guard: &std::sync::MutexGuard<'_, ()>,
        record: &InternalServiceWorkerRecord,
    ) {
        if record.session.visibility() != InternalWorkerVisibility::ParentClient {
            return;
        }
        let Some((parent_tx, parent_session_id)) = self.parent_protocol.lock().unwrap().clone()
        else {
            return;
        };
        record.protocol_terminal.store(true, Ordering::Release);
        let _ = parent_tx.send(Event::InternalWorkerRemoved {
            worker: record.protocol_ref(Some(parent_session_id)),
        });
    }
}

fn publish_initial_internal_snapshot(
    parent_tx: &broadcast::Sender<Event>,
    worker: &InternalWorkerRef,
    protocol_emit_lock: &Mutex<()>,
    protocol_terminal: &AtomicBool,
    published: &super::published::PublishedProtocol,
) {
    let _emit_guard = protocol_emit_lock
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if protocol_terminal.load(Ordering::Acquire) {
        return;
    }
    let mut snapshot = published.snapshot.lock().unwrap();
    snapshot.snapshot.worker = worker.clone();
    let event = internal_worker_live_snapshot(snapshot.snapshot.clone()).unwrap_or_else(|| {
        Event::InternalWorkerSnapshot {
            snapshot: snapshot.snapshot.clone(),
        }
    });
    let _ = parent_tx.send(Event::InternalWorker {
        worker: worker.clone(),
        event: Box::new(event),
    });
}

// Retained publication replaces committed history and ends already-published
// identities; it never manufactures a live WorkerState or a runnable Snapshot.
fn retained_terminal_events(snapshot: &InternalWorkerSnapshot) -> Vec<Event> {
    let mut events = vec![Event::InternalWorkerSnapshot {
        snapshot: snapshot.clone(),
    }];
    for child in &snapshot.internal_workers {
        events.extend(retained_terminal_events(child).into_iter().map(|event| {
            Event::InternalWorker {
                worker: child.worker.clone(),
                event: Box::new(event),
            }
        }));
    }
    if let Some(session) = &snapshot.session {
        events.push(Event::SegmentRotated {
            session: session.clone(),
        });
    }
    if let Some(message) = &snapshot.error {
        events.push(Event::Error {
            code: protocol::ErrorCode::Internal,
            message: message.clone(),
        });
    }
    events.push(Event::Shutdown);
    events
}

fn internal_worker_live_snapshot(snapshot: InternalWorkerSnapshot) -> Option<Event> {
    Some(Event::Snapshot {
        session: snapshot.session?,
        greeting: snapshot.greeting?,
        state: snapshot.state?,
        in_flight: snapshot.in_flight,
        internal_workers: snapshot.internal_workers,
        sub_worker_restore_diagnostics: snapshot.sub_worker_restore_diagnostics,
    })
}

impl Drop for SpawnedWorkerRegistry {
    fn drop(&mut self) {
        self.bash_output.get_mut().unwrap().revoke();
        let Some(parent_scope) = &self.parent_scope else {
            return;
        };
        let Ok(records) = self.internal_records.lock() else {
            return;
        };
        let write_rules = records
            .iter()
            .filter(|record| !record.scope_reclaimed.load(Ordering::Acquire))
            .flat_map(delegated_write_rules)
            .collect::<Vec<_>>();
        // Empty prepared registries own no delegations, including when abandoned or rejected.
        if write_rules.is_empty() {
            return;
        }
        let _ = parent_scope.update(|current| current.with_removed_deny_rules(write_rules));
    }
}

fn delegated_write_rules(record: &InternalSpawnedWorkerRecord) -> Vec<ScopeRule> {
    record
        .scope_delegated
        .iter()
        .filter(|rule| rule.permission == Permission::Write)
        .cloned()
        .collect()
}

fn reclaimed_child_from_metadata(child: &WorkerSpawnedChild) -> WorkerReclaimedChild {
    WorkerReclaimedChild {
        worker_name: child.worker_name.clone(),
        scope_delegated: child.scope_delegated.clone(),
    }
}

fn reclaim_record(
    parent_name: &str,
    parent_scope: Option<&SharedScope>,
    record: &SpawnedWorkerRecord,
) -> io::Result<()> {
    let path = worker_allocation::default_allocation_path().map_err(io::Error::other)?;
    let mut guard = worker_allocation::LockFileGuard::open(&path).map_err(io::Error::other)?;
    match worker_allocation::reclaim_delegated_scope(
        &mut guard,
        parent_name,
        &record.worker_name,
        &record.scope_delegated,
    ) {
        Ok(()) | Err(worker_allocation::ScopeLockError::UnknownWorker(_)) => {}
        Err(error) => return Err(io::Error::other(error)),
    }
    drop(guard);
    if let Some(parent_scope) = parent_scope {
        let write_rules = record
            .scope_delegated
            .iter()
            .filter(|rule| rule.permission == Permission::Write)
            .cloned()
            .collect::<Vec<_>>();
        parent_scope
            .update(|current| current.with_removed_deny_rules(write_rules))
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    }
    Ok(())
}

fn record_from_worker_state(child: &WorkerSpawnedChild) -> io::Result<SpawnedWorkerRecord> {
    let scope_delegated = child
        .scope_delegated
        .iter()
        .map(|rule| {
            let permission = match rule.permission.as_str() {
                "read" => Permission::Read,
                "write" => Permission::Write,
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unsupported spawned-worker permission `{other}`"),
                    ));
                }
            };
            Ok(ScopeRule {
                target: rule.target.clone(),
                permission,
                recursive: rule.recursive,
                symlink_policy: rule.symlink_policy,
            })
        })
        .collect::<io::Result<Vec<_>>>()?;
    Ok(SpawnedWorkerRecord {
        worker_name: child.worker_name.clone(),
        socket_path: child.socket_path.clone(),
        scope_delegated,
        callback_address: child.callback_address.clone(),
    })
}

fn bounded_tool_name(name: &str) -> String {
    let mut bounded = name
        .chars()
        .take(STOP_SUMMARY_TOOL_NAME_LIMIT)
        .collect::<String>();
    if name.chars().count() > STOP_SUMMARY_TOOL_NAME_LIMIT {
        bounded.push('…');
    }
    bounded
}

fn store_error_to_io(error: WorkerStoreError) -> io::Error {
    io::Error::other(error)
}

#[cfg(test)]
mod tests {
    //! Legacy restore cases connect the registry to canonical aggregate storage,
    //! runtime projections, and temporary SharedScope rules. Successful apply uses
    //! a corrupt legacy record to exercise durable clearing without consulting the
    //! process-global legacy allocation file; valid-record scope reclaim is also
    //! covered by the existing external restore test.

    use std::path::PathBuf;
    use std::time::Duration;

    use manifest::{Scope, ScopeConfig};
    use session_store::{LogEntry, WorkerAggregateStore, WorkerMetadata, WorkerSpawnedScopeRule};
    use tempfile::TempDir;

    use super::*;
    use crate::internal_worker::{
        WorkerStatus, test_internal_worker_session, test_internal_worker_session_with_greeting,
    };

    struct LegacyRestoreFixture {
        runtime_dir: Arc<RuntimeDir>,
        store: WorkerAggregateStore,
        parent_scope: SharedScope,
        scope_root: PathBuf,
        metadata_path: PathBuf,
        // Keep all storage and scope paths alive until the other fixture fields are dropped.
        _root: TempDir,
    }

    impl LegacyRestoreFixture {
        async fn new(permission: &str) -> Self {
            let root = TempDir::new().unwrap();
            let scope_root = root.path().join("scope");
            std::fs::create_dir(&scope_root).unwrap();
            let aggregate = root.path().join("aggregate");
            let store = WorkerAggregateStore::new(&aggregate, "parent").unwrap();
            let runtime_dir = Arc::new(
                RuntimeDir::create(&root.path().join("runtime"), "parent")
                    .await
                    .unwrap(),
            );
            let mut metadata =
                WorkerMetadata::new("parent", None).with_workspace_id("restore-test-workspace");
            metadata.spawned_children.push(WorkerSpawnedChild {
                worker_name: "legacy-child".into(),
                socket_path: root.path().join("legacy.sock"),
                callback_address: runtime_dir.path().join("sock"),
                scope_delegated: vec![WorkerSpawnedScopeRule {
                    target: scope_root.clone(),
                    permission: permission.into(),
                    recursive: true,
                    symlink_policy: Default::default(),
                }],
            });
            store.write(&metadata).unwrap();
            let write_rule = ScopeRule {
                target: scope_root.clone(),
                permission: Permission::Write,
                recursive: true,
                symlink_policy: Default::default(),
            };
            let parent_scope = SharedScope::new(
                Scope::from_config(&ScopeConfig {
                    allow: vec![write_rule.clone()],
                    deny: vec![write_rule],
                })
                .unwrap(),
            );
            Self {
                runtime_dir,
                store,
                parent_scope,
                scope_root,
                metadata_path: aggregate.join("metadata.json"),
                _root: root,
            }
        }

        fn prepare(&self) -> PreparedSpawnedWorkerRegistryLoad<WorkerAggregateStore> {
            SpawnedWorkerRegistry::prepare_from_worker_state_with_reclaim(
                self.runtime_dir.clone(),
                self.store.clone(),
                "parent".into(),
                Some(self.parent_scope.clone()),
            )
            .unwrap()
        }

        fn projection_path(&self) -> PathBuf {
            self.runtime_dir.path().join("spawned_workers.json")
        }
    }

    #[tokio::test]
    async fn registry_preparation_and_abandonment_leave_legacy_state_unchanged() {
        for projection_exists in [false, true] {
            let fixture = LegacyRestoreFixture::new("write").await;
            if projection_exists {
                // Projection contents are deliberately not decoded during preparation.
                std::fs::write(fixture.projection_path(), b"obsolete projection").unwrap();
            }
            let metadata_before = std::fs::read(&fixture.metadata_path).unwrap();
            let projection_before = std::fs::read(fixture.projection_path()).ok();
            let scope_before = fixture.parent_scope.snapshot();
            assert!(!scope_before.is_writable(&fixture.scope_root));

            let prepared = fixture.prepare();

            assert!(prepared.reclaimed_unreachable);
            assert!(prepared.registry.list_internal().is_empty());
            assert!(prepared.registry.internal_worker_snapshots().is_empty());
            assert_eq!(
                std::fs::read(&fixture.metadata_path).unwrap(),
                metadata_before
            );
            assert_eq!(
                std::fs::read(fixture.projection_path()).ok(),
                projection_before
            );
            assert!(Arc::ptr_eq(&scope_before, &fixture.parent_scope.snapshot()));
            assert!(!fixture.runtime_dir.path().join("sock").exists());
            drop(prepared);
            assert_eq!(
                std::fs::read(&fixture.metadata_path).unwrap(),
                metadata_before
            );
            assert_eq!(
                std::fs::read(fixture.projection_path()).ok(),
                projection_before
            );
            assert!(Arc::ptr_eq(&scope_before, &fixture.parent_scope.snapshot()));
        }
    }

    #[tokio::test]
    async fn prepared_apply_clears_canonical_children_and_projection_on_same_registry() {
        let fixture = LegacyRestoreFixture::new("unsupported-legacy-permission").await;
        std::fs::write(fixture.projection_path(), b"obsolete projection").unwrap();
        let scope_before = fixture.parent_scope.snapshot();
        let mut prepared = fixture.prepare();
        let shared_registry = prepared.registry.clone();
        // Unrelated metadata may advance while tools are initialized.
        fixture.store.add_peer("parent", "new-peer").unwrap();
        let mut expected = fixture.store.read_by_name("parent").unwrap().unwrap();
        expected.reclaimed_children.extend(
            expected
                .spawned_children
                .iter()
                .map(reclaimed_child_from_metadata),
        );
        expected.spawned_children.clear();

        let loaded = prepared.apply().await.unwrap();

        assert!(loaded.reclaimed_unreachable);
        assert!(Arc::ptr_eq(&shared_registry, &loaded.registry));
        assert!(shared_registry.list_internal().is_empty());
        assert_eq!(
            fixture.store.read_by_name("parent").unwrap(),
            Some(expected)
        );
        let projection: serde_json::Value =
            serde_json::from_slice(&std::fs::read(fixture.projection_path()).unwrap()).unwrap();
        assert_eq!(projection, serde_json::json!([]));
        // Corrupt records are audited and cleared, not interpreted as scope grants.
        assert!(Arc::ptr_eq(&scope_before, &fixture.parent_scope.snapshot()));
        assert!(
            !fixture
                .parent_scope
                .snapshot()
                .is_writable(&fixture.scope_root)
        );
        assert!(!fixture.runtime_dir.path().join("sock").exists());
    }

    #[tokio::test]
    async fn prepared_apply_rejects_child_source_drift_before_any_effects() {
        for drift in ["scope", "socket", "removal", "metadata-deletion"] {
            let fixture = LegacyRestoreFixture::new("write").await;
            std::fs::write(fixture.projection_path(), b"obsolete projection").unwrap();
            let scope_before = fixture.parent_scope.snapshot();
            let mut prepared = fixture.prepare();
            if drift == "metadata-deletion" {
                fixture.store.delete_by_name("parent").unwrap();
            } else {
                fixture
                    .store
                    .update_by_name("parent", |metadata| match drift {
                        "scope" => {
                            metadata.spawned_children[0].scope_delegated[0].recursive = false
                        }
                        "socket" => {
                            metadata.spawned_children[0].socket_path =
                                fixture.runtime_dir.path().join("replacement.sock");
                        }
                        "removal" => metadata.spawned_children.clear(),
                        _ => unreachable!(),
                    })
                    .unwrap();
            }
            let metadata_before = std::fs::read(&fixture.metadata_path).ok();
            let projection_before = std::fs::read(fixture.projection_path()).unwrap();

            let error = prepared
                .apply()
                .await
                .err()
                .expect("source drift must fail");

            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(std::fs::read(&fixture.metadata_path).ok(), metadata_before);
            assert_eq!(
                std::fs::read(fixture.projection_path()).unwrap(),
                projection_before
            );
            assert!(Arc::ptr_eq(&scope_before, &fixture.parent_scope.snapshot()));
            assert!(!fixture.runtime_dir.path().join("sock").exists());
        }
    }

    #[tokio::test]
    async fn prepared_apply_clears_projection_only_without_reporting_child_reclaim() {
        let fixture = LegacyRestoreFixture::new("write").await;
        fixture
            .store
            .set_spawned_children("parent", Vec::new())
            .unwrap();
        std::fs::write(fixture.projection_path(), b"obsolete projection").unwrap();
        let metadata_before = std::fs::read(&fixture.metadata_path).unwrap();
        let mut prepared = fixture.prepare();
        assert!(!prepared.reclaimed_unreachable);

        let loaded = prepared.apply().await.unwrap();

        assert!(!loaded.reclaimed_unreachable);
        assert_eq!(
            std::fs::read(&fixture.metadata_path).unwrap(),
            metadata_before
        );
        let projection: serde_json::Value =
            serde_json::from_slice(&std::fs::read(fixture.projection_path()).unwrap()).unwrap();
        assert_eq!(projection, serde_json::json!([]));
    }

    #[tokio::test]
    async fn prepared_apply_projection_failure_keeps_canonical_children_and_scope() {
        let fixture = LegacyRestoreFixture::new("write").await;
        std::fs::create_dir(fixture.projection_path()).unwrap();
        let metadata_before = std::fs::read(&fixture.metadata_path).unwrap();
        let scope_before = fixture.parent_scope.snapshot();
        let mut prepared = fixture.prepare();

        assert!(prepared.apply().await.is_err());

        assert_eq!(
            std::fs::read(&fixture.metadata_path).unwrap(),
            metadata_before
        );
        assert!(fixture.projection_path().is_dir());
        assert!(Arc::ptr_eq(&scope_before, &fixture.parent_scope.snapshot()));
    }

    fn registry() -> Arc<SpawnedWorkerRegistry> {
        let scope = Scope::from_config(&ScopeConfig {
            allow: vec![ScopeRule {
                target: std::path::PathBuf::from("/tmp"),
                permission: Permission::Read,
                recursive: true,
                symlink_policy: Default::default(),
            }],
            deny: Vec::new(),
        })
        .unwrap();
        SpawnedWorkerRegistry::new_internal("parent".into(), SharedScope::new(scope))
    }

    async fn record(
        name: &str,
        visibility: InternalWorkerVisibility,
    ) -> (InternalSpawnedWorkerRecord, broadcast::Sender<Event>) {
        record_with_greeting(name, visibility, None).await
    }

    async fn record_with_greeting(
        name: &str,
        visibility: InternalWorkerVisibility,
        greeting: Option<protocol::Greeting>,
    ) -> (InternalSpawnedWorkerRecord, broadcast::Sender<Event>) {
        let (session, sender) = test_internal_worker_session_with_greeting(visibility, greeting);
        let root = std::path::PathBuf::from("/tmp");
        let scope = Scope::from_config(&ScopeConfig {
            allow: vec![ScopeRule {
                target: root.clone(),
                permission: Permission::Read,
                recursive: true,
                symlink_policy: Default::default(),
            }],
            deny: Vec::new(),
        })
        .unwrap();
        let source = workdir::WorkdirToolBroker::new(Arc::new(
            workdir::LocalWorkdirSession::materialized_bound(
                workdir::Workdir::new("registry-test"),
                root.clone(),
                root,
                SharedScope::new(scope),
                workdir::WorkdirSessionCapabilities::ALL,
            ),
        ));
        let delegation = source
            .scope(workdir::WorkdirToolScope {
                rules: vec![workdir::WorkdirToolScopeRule {
                    target: workdir::WorkdirPath::new("").unwrap(),
                    permission: workdir::WorkdirToolScopePermission::Read,
                    recursive: true,
                    symlink_policy: Default::default(),
                }],
                cwd: workdir::WorkdirPath::new("").unwrap(),
                command: false,
            })
            .await
            .unwrap();
        (
            InternalSpawnedWorkerRecord::new(
                name.into(),
                Vec::new(),
                Arc::new(
                    workdir::WorkdirScopeLeaseSet::from_single(
                        workdir::WorkdirAttachmentAlias::new("workdir").unwrap(),
                        delegation,
                    )
                    .unwrap(),
                ),
                Vec::new(),
                session,
                registry(),
                None,
            ),
            sender,
        )
    }

    #[tokio::test]
    async fn selected_session_reads_only_root_published_descendants_and_retained_visibility() {
        let registry = registry();
        let select_snapshot = |id: &str| {
            registry
                .internal_worker_snapshots()
                .into_iter()
                .find_map(|snapshot| {
                    match crate::ipc::protocol_session::project_worker_protocol_snapshot(
                        Event::InternalWorkerSnapshot { snapshot },
                        Some(id),
                    ) {
                        Ok(Event::InternalWorkerSnapshot { snapshot }) => Some(snapshot),
                        _ => None,
                    }
                })
        };
        let (child, _tx) = record("same-name", InternalWorkerVisibility::ParentClient).await;
        let (grandchild, _tx) = record("same-name", InternalWorkerVisibility::ParentClient).await;
        let (private, _tx) = record("private", InternalWorkerVisibility::ServicePrivate).await;
        let child_id = child.session.session_id_string();
        let grandchild_id = grandchild.session.session_id_string();
        let private_id = private.session.session_id_string();
        child
            .child_registry
            .internal_records
            .lock()
            .unwrap()
            .push(grandchild.clone());
        registry
            .internal_records
            .lock()
            .unwrap()
            .extend([child.clone(), private]);
        assert!(
            select_snapshot(&grandchild_id).is_none(),
            "child-registry membership is not yet published at the root"
        );
        assert!(select_snapshot(&private_id).is_none());
        assert!(select_snapshot("same-name").is_none());

        let mut published_grandchild = grandchild
            .published
            .snapshot
            .lock()
            .unwrap()
            .snapshot
            .clone();
        published_grandchild.worker.parent_session_id = Some(child_id.clone());
        published_grandchild.error = Some("retained observation".into());
        published_grandchild.state = None;
        published_grandchild.greeting = None;
        child
            .published
            .snapshot
            .lock()
            .unwrap()
            .snapshot
            .internal_workers
            .push(published_grandchild);
        let selected = select_snapshot(&grandchild_id).unwrap();
        assert_eq!(
            selected.worker.parent_session_id.as_deref(),
            Some(child_id.as_str())
        );
        assert!(selected.state.is_none());
        assert!(selected.greeting.is_none());
        assert_eq!(selected.error.as_deref(), Some("retained observation"));

        // A newer child source is deliberately not eligible until forwarded.
        grandchild.session.force_status(WorkerStatus::Running);
        assert!(select_snapshot(&grandchild_id).unwrap().state.is_none());
        registry
            .internal_records
            .lock()
            .unwrap()
            .retain(|record| record.session.session_id_string() != child_id);
        registry.retain_internal_observation(child);
        assert!(select_snapshot(&child_id).is_some());
        assert!(select_snapshot(&grandchild_id).is_some());
        assert!(select_snapshot("missing").is_none());
    }

    #[tokio::test]
    async fn newly_retained_sessions_publish_discovery_without_a_runnable_snapshot() {
        let registry = registry();
        let (parent_tx, mut parent_rx) = broadcast::channel(16);
        registry.attach_parent_protocol(parent_tx, "parent-session".into());
        let (retained, _tx) = record("retained", InternalWorkerVisibility::ParentClient).await;
        {
            let mut published = retained.published.snapshot.lock().unwrap();
            published.snapshot.state = None;
            published.snapshot.status = protocol::WorkerStatus::Stopped;
            published.snapshot.error = Some("retained unavailable".into());
        }
        registry.retain_internal_observation(retained);
        let discovery = crate::ipc::protocol_session::project_worker_protocol_event(
            parent_rx.recv().await.unwrap(),
            None,
        )
        .unwrap();
        let Event::InternalWorker { event, .. } = discovery else {
            panic!("expected retained discovery wrapper");
        };
        let Event::InternalWorkerSnapshot { snapshot } = *event else {
            panic!("expected retained discovery");
        };
        assert!(snapshot.session.is_none());
        assert!(snapshot.state.is_none());
        assert!(snapshot.greeting.is_none());
        assert_eq!(snapshot.status, protocol::WorkerStatus::Stopped);
        assert_eq!(snapshot.error.as_deref(), Some("retained unavailable"));
        assert!(registry.internal_worker_snapshots()[0].session.is_some());
    }

    #[tokio::test]
    async fn parent_visible_internal_attachment_resolves_by_session_identity() {
        let registry = registry();
        let (visible, _visible_tx) =
            record("visible", InternalWorkerVisibility::ParentClient).await;
        let session_id = visible.session.session_id_string();
        let image = vec![2, 4, 6, 8];
        let entry_id = "visible-image-entry";
        let attachment_id =
            session_store::session_tool_attachment_id(entry_id, 0, "image/png", &image);
        visible
            .session
            .publish_test_entry(LogEntry::AnnotatedToolResult {
                ts: 1,
                entry: session_store::LoggedHistoryEntry {
                    item: session_store::LoggedItem::ToolResult {
                        call_id: "visible-image-call".into(),
                        summary: "visible image".into(),
                        content: None,
                        attachments: vec![session_store::logged_item::LoggedAttachment::Image {
                            mime_type: "image/png".into(),
                            data: image.clone(),
                        }],
                        disposition: agen::tool::ToolResultDisposition::Success,
                        is_error: false,
                    },
                    metadata: session_store::LoggedSessionHistoryMetadata {
                        input_metadata: None,
                        entry_id: session_store::LoggedSessionHistoryEntryId(entry_id.into()),
                        origin: session_store::LoggedSessionHistoryOrigin::LegacyUnknown,
                        derivation: None,
                    },
                },
            });
        registry.internal_records.lock().unwrap().push(visible);

        let attachment = registry
            .session_attachment(&session_id, &attachment_id, 1024)
            .expect("visible session")
            .expect("visible attachment");
        assert_eq!(attachment.data, image);

        let (private, _private_tx) =
            record("private", InternalWorkerVisibility::ServicePrivate).await;
        let private_session_id = private.session.session_id_string();
        registry.internal_records.lock().unwrap().push(private);
        assert!(
            registry
                .session_attachment(&private_session_id, &attachment_id, 1024)
                .is_none(),
            "service-private sessions must not become parent-fetchable"
        );
    }

    #[tokio::test]
    async fn visible_internal_worker_starts_with_own_live_snapshot_metadata() {
        let registry = registry();
        let (parent_tx, mut parent_rx) = broadcast::channel(16);
        registry.attach_parent_protocol(parent_tx, "parent-session".into());
        let greeting = protocol::Greeting {
            worker_name: "research".into(),
            cwd: "/child".into(),
            provider: "provider".into(),
            model: "child-model".into(),
            reasoning: Some(protocol::ReasoningConfig::Effort {
                effort: "high".into(),
            }),
            scope_summary: "child scope".into(),
            tools: Vec::new(),
            context_window: 64_000,
            context_tokens: 12_000,
            context_usage: Some(protocol::ContextUsage {
                tokens: 12_000,
                source: protocol::ContextTokenSource::Measured,
            }),
        };
        let (record, child_tx) = record_with_greeting(
            "research",
            InternalWorkerVisibility::ParentClient,
            Some(greeting),
        )
        .await;
        registry
            .internal_records
            .lock()
            .unwrap()
            .push(record.clone());

        registry.start_protocol_forwarding(record);

        let initial = tokio::time::timeout(Duration::from_secs(1), parent_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            initial,
            Event::InternalWorker {
                event,
                ..
            } if matches!(
                *event,
                Event::Snapshot {
                    greeting: protocol::Greeting {
                        ref model,
                        context_window: 64_000,
                        ..
                    },
                    ..
                } if model == "child-model"
            )
        ));

        child_tx
            .send(Event::ContextUsage {
                usage: Some(protocol::ContextUsage {
                    tokens: 14_000,
                    source: protocol::ContextTokenSource::Estimated,
                }),
            })
            .unwrap();
        let update = tokio::time::timeout(Duration::from_secs(1), parent_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            update,
            Event::InternalWorker {
                event,
                ..
            } if matches!(
                *event,
                Event::ContextUsage {
                    usage: Some(protocol::ContextUsage {
                        tokens: 14_000,
                        source: protocol::ContextTokenSource::Estimated,
                    })
                }
            )
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parent_publication_gate_serializes_snapshot_live_and_terminal_events() {
        let registry = registry();
        let (parent_tx, mut parent_rx) = broadcast::channel(16);
        registry.attach_parent_protocol(parent_tx.clone(), "parent-session".into());
        let (record, child_tx) = record_with_greeting(
            "research",
            InternalWorkerVisibility::ParentClient,
            Some(protocol::Greeting {
                worker_name: "research".into(),
                cwd: "/child".into(),
                provider: "provider".into(),
                model: "child-model".into(),
                reasoning: None,
                scope_summary: "child scope".into(),
                tools: Vec::new(),
                context_window: 64_000,
                context_tokens: 0,
                context_usage: None,
            }),
        )
        .await;
        registry
            .internal_records
            .lock()
            .unwrap()
            .push(record.clone());

        // Capturing before acquiring the gate would publish the obsolete Idle state.
        let guard = registry.protocol_snapshot_publish_guard();
        let worker_ref = record.protocol_ref(Some("parent-session".into()));
        let gate = registry.protocol_publish_lock.clone();
        let terminal = record.protocol_terminal.clone();
        let published = record.published.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let publisher = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            publish_initial_internal_snapshot(
                &parent_tx,
                &worker_ref,
                &gate,
                &terminal,
                &published,
            );
        });
        started_rx.recv().unwrap();
        record.session.force_status(WorkerStatus::Running);
        assert!(matches!(
            parent_rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        drop(guard);
        publisher.join().unwrap();
        let Event::InternalWorker { event, .. } = parent_rx.recv().await.unwrap() else {
            panic!("expected child snapshot");
        };
        let Event::Snapshot { state, .. } = *event else {
            panic!("expected snapshot");
        };
        assert_eq!(state, protocol::WorkerStatus::Idle.into());

        registry.start_protocol_forwarding(record.clone());
        parent_rx.recv().await.unwrap(); // initial snapshot from forwarding
        let guard = registry.protocol_snapshot_publish_guard();
        child_tx
            .send(Event::TextDone {
                text: "live".into(),
            })
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), parent_rx.recv())
                .await
                .is_err()
        );
        drop(guard);
        assert!(
            matches!(parent_rx.recv().await.unwrap(), Event::InternalWorker { event, .. }
            if matches!(*event, Event::TextDone { ref text } if text == "live"))
        );

        {
            let guard = registry.protocol_snapshot_publish_guard();
            registry.publish_internal_removal(&guard, &record);
        }
        assert!(matches!(
            parent_rx.recv().await.unwrap(),
            Event::InternalWorkerRemoved { .. }
        ));
        child_tx
            .send(Event::TextDone {
                text: "must not publish".into(),
            })
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), parent_rx.recv())
                .await
                .is_err()
        );
    }

    /// Connects both real forwarders to the reconnect projection. The source
    /// session fixture injects deterministic overlap; no Runtime/UI is involved.
    #[tokio::test]
    async fn reconnect_projection_keeps_nested_completion_across_overlapping_parent_snapshots() {
        let root = TempDir::new().unwrap();
        for service in [false, true] {
            let mut forwarded = Vec::new();
            let reconnect =
                observation_fixture::exercise_snapshot_overlap(root.path(), service, |event| {
                    forwarded.push(event)
                })
                .await;
            // Assert the reconnect result independently of fixture construction.
            let child = &reconnect.internal_workers[0];
            let mut child_finished: protocol::WorkerStateSnapshot =
                protocol::WorkerStatus::Idle.into();
            child_finished.state_sequence = 4;
            child_finished.last_finished_submission_request_id = Some("child-run".into());
            let mut grandchild_finished = child_finished.clone();
            grandchild_finished.state_sequence = 31;
            grandchild_finished.last_finished_submission_request_id = Some("grandchild-run".into());
            assert_eq!(
                child.state.as_ref(),
                Some(&child_finished),
                "service={service}"
            );
            assert_eq!(child.status, protocol::WorkerStatus::Idle);
            assert_eq!(
                child.internal_workers[0].state.as_ref(),
                Some(&grandchild_finished),
                "service={service}"
            );
            assert_eq!(
                child.internal_workers[0].status,
                protocol::WorkerStatus::Idle
            );
            assert_eq!(
                forwarded.len(),
                5,
                "paired baseline plus all overlap events"
            );
            // The consumer must still see the real overlap, not a normalized
            // replacement event that could conceal a downstream rollback.
            let Event::InternalWorker { event, .. } = forwarded.last().unwrap() else {
                panic!("expected forwarded child event");
            };
            let Event::Snapshot {
                internal_workers, ..
            } = event.as_ref()
            else {
                panic!("expected overlapping full Snapshot");
            };
            let old_child = &internal_workers[0];
            assert_eq!(old_child.state.as_ref().unwrap().state_sequence, 3);
            assert_eq!(old_child.status, protocol::WorkerStatus::Running);
            assert_eq!(
                old_child.internal_workers[0]
                    .state
                    .as_ref()
                    .unwrap()
                    .state_sequence,
                30
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconnect_snapshot_excludes_buffered_child_state_history_and_deltas() {
        let registry = registry();
        let (parent_tx, mut parent_rx) = broadcast::channel(32);
        registry.attach_parent_protocol(parent_tx, "parent-session".into());
        let (record, child_tx) = record("buffered", InternalWorkerVisibility::ParentClient).await;
        registry
            .internal_records
            .lock()
            .unwrap()
            .push(record.clone());
        registry.start_protocol_forwarding(record.clone());
        parent_rx.recv().await.unwrap(); // paired no-greeting discovery

        child_tx
            .send(Event::WorkerState {
                snapshot: protocol::WorkerStatus::Running.into(),
            })
            .unwrap();
        parent_rx.recv().await.unwrap();
        let guard = registry.protocol_snapshot_publish_guard();
        record.session.emit_test_text_delta("not yet published");
        let entry = crate::session_history::test_logged_history_entry(agen::Item::user_message(
            "future history",
        ));
        record
            .session
            .publish_test_entry(LogEntry::AnnotatedUserInput {
                ts: 1,
                segments: vec![protocol::Segment::text("future history")],
                history: vec![entry],
                extensions: Vec::new(),
            });
        record.session.force_status(WorkerStatus::Idle);
        child_tx
            .send(Event::WorkerState {
                snapshot: protocol::WorkerStatus::Idle.into(),
            })
            .unwrap();
        let snapshot = registry.internal_worker_snapshots().pop().unwrap();
        assert_eq!(snapshot.status, protocol::WorkerStatus::Running);
        assert!(snapshot.session.as_ref().unwrap().entries.is_empty());
        assert!(snapshot.in_flight.is_empty());
        drop(guard);
        // The reconnect baseline is the exact published prefix, not the child's
        // newer Idle/history state followed by buffered older output.
        let mut replay = super::super::published::PublishedSnapshot::new(snapshot);
        for _ in 0..3 {
            let Event::InternalWorker { event, .. } =
                tokio::time::timeout(Duration::from_secs(1), parent_rx.recv())
                    .await
                    .unwrap()
                    .unwrap()
            else {
                panic!("expected child event");
            };
            super::super::published::apply(&mut replay, &event, &record.session);
        }
        let current = registry.internal_worker_snapshots().pop().unwrap();
        assert_eq!(replay.snapshot.status, current.status);
        assert_eq!(replay.snapshot.session, current.session);
        assert_eq!(replay.snapshot.in_flight, current.in_flight);
        assert_eq!(current.status, protocol::WorkerStatus::Idle);
        assert_eq!(current.session.as_ref().unwrap().entries.len(), 1);
    }

    #[tokio::test]
    async fn prepared_projection_does_not_replay_pre_forwarding_deltas_twice() {
        let registry = registry();
        let (parent_tx, mut parent_rx) = broadcast::channel(16);
        registry.attach_parent_protocol(parent_tx, "parent-session".into());
        let (record, child_tx) = record("early", InternalWorkerVisibility::ParentClient).await;
        registry
            .internal_records
            .lock()
            .unwrap()
            .push(record.clone());
        record.session.force_status(WorkerStatus::Running);
        child_tx
            .send(Event::WorkerState {
                snapshot: protocol::WorkerStatus::Running.into(),
            })
            .unwrap();
        record.session.emit_test_text_delta("once");
        let initial = registry.internal_worker_snapshots().pop().unwrap();
        assert_eq!(initial.status, protocol::WorkerStatus::Idle);
        assert!(initial.in_flight.is_empty());
        registry.start_protocol_forwarding(record.clone());
        parent_rx.recv().await.unwrap(); // paired no-greeting discovery

        parent_rx.recv().await.unwrap();
        parent_rx.recv().await.unwrap();
        let published = registry.internal_worker_snapshots().pop().unwrap();
        assert_eq!(published.status, protocol::WorkerStatus::Running);
        assert!(matches!(published.in_flight.blocks.as_slice(),
            [protocol::InFlightBlock::Text { text, .. }] if text == "once"));
    }

    #[tokio::test]
    async fn lagged_child_stream_reports_incomplete_projection_without_replaying_tail() {
        let registry = registry();
        let (parent_tx, mut parent_rx) = broadcast::channel(16);
        registry.attach_parent_protocol(parent_tx, "parent-session".into());
        let (record, child_tx) = record("lagged", InternalWorkerVisibility::ParentClient).await;
        registry
            .internal_records
            .lock()
            .unwrap()
            .push(record.clone());
        for _ in 0..300 {
            child_tx
                .send(Event::TextDelta {
                    text: "lost prefix".into(),
                })
                .unwrap();
        }
        registry.start_protocol_forwarding(record.clone());
        parent_rx.recv().await.unwrap(); // paired no-greeting discovery

        assert!(matches!(
            parent_rx.recv().await.unwrap(),
            Event::InternalWorkerObservationUnavailable { .. }
        ));
        let event = parent_rx.recv().await.unwrap();
        assert!(matches!(event, Event::InternalWorker { event, .. }
            if matches!(*event, Event::Error { ref message, .. } if message.contains("projection is incomplete"))));
        let published = registry.internal_worker_snapshots().pop().unwrap();
        assert!(
            published
                .error
                .as_deref()
                .unwrap()
                .contains("stop and recreate")
        );
        assert!(published.in_flight.is_empty());
        assert!(published.state.is_none());
        assert!(internal_worker_live_snapshot(published).is_none());
        assert!(matches!(
            parent_rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn visible_internal_output_is_wrapped_after_registry_insertion() {
        let registry = registry();
        let (parent_tx, mut parent_rx) = broadcast::channel(16);
        registry.attach_parent_protocol(parent_tx, "parent-session".into());
        let (record, child_tx) = record("research", InternalWorkerVisibility::ParentClient).await;
        registry
            .internal_records
            .lock()
            .unwrap()
            .push(record.clone());
        registry.start_protocol_forwarding(record.clone());
        parent_rx.recv().await.unwrap(); // paired no-greeting discovery

        child_tx
            .send(Event::TextDone {
                text: "answer".into(),
            })
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(1), parent_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            event,
            Event::InternalWorker { worker, event }
                if worker.name == "research"
                    && worker.parent_session_id.as_deref() == Some("parent-session")
                    && matches!(*event, Event::TextDone { ref text } if text == "answer")
        ));
        record
            .session
            .publish_test_entry(LogEntry::AnnotatedUserInput {
                ts: 1,
                segments: vec![protocol::Segment::text("question")],
                history: vec![crate::session_history::test_logged_history_entry(
                    agen::Item::user_message("question"),
                )],
                extensions: Vec::new(),
            });
        let committed = tokio::time::timeout(Duration::from_secs(1), parent_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            committed,
            Event::InternalWorker { event, .. }
                if matches!(*event, Event::UserMessage { .. })
        ));
        let snapshots = registry.internal_worker_snapshots();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].session.as_ref().unwrap().entries.len(), 1);

        record
            .session
            .publish_test_entry(LogEntry::AnnotatedAssistantItem {
                ts: 2,
                entry: crate::session_history::test_logged_history_entry(
                    agen::Item::assistant_message("answer"),
                ),
            });
        let committed = parent_rx.recv().await.unwrap();
        assert!(matches!(committed, Event::InternalWorker { event, .. }
            if matches!(*event, Event::SessionEntryCommitted { .. })));

        record.session.emit_test_text_delta("partial");
        let streamed = tokio::time::timeout(Duration::from_secs(1), parent_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            streamed,
            Event::InternalWorker { event, .. }
                if matches!(*event, Event::TextDelta { ref text } if text == "partial")
        ));
        let snapshots = registry.internal_worker_snapshots();
        assert_eq!(snapshots[0].in_flight.blocks.len(), 1);
    }

    #[tokio::test]
    async fn service_worker_is_parent_visible_but_not_subworker_controllable() {
        let registry = registry();
        let (parent_tx, mut parent_rx) = broadcast::channel(16);
        registry.attach_parent_protocol(parent_tx, "parent-session".into());
        let (session, child_tx) =
            test_internal_worker_session(InternalWorkerVisibility::ParentClient);
        let session_id = session.session_id_string();

        let worker_ref = registry
            .attach_service(InternalServiceWorkerRecord::new(
                "compaction",
                "Compaction",
                session,
            ))
            .unwrap();
        assert!(matches!(
            worker_ref.kind,
            InternalWorkerKind::Service { ref kind } if kind == "compaction"
        ));
        assert!(registry.list_internal().is_empty());
        assert!(
            matches!(parent_rx.recv().await.unwrap(), Event::InternalWorker { event, .. }
            if matches!(event.as_ref(), Event::InternalWorkerSnapshot { snapshot }
                if snapshot.greeting.is_none() && snapshot.session.is_some()))
        );

        child_tx
            .send(Event::TextDone {
                text: "summary candidate".into(),
            })
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(1), parent_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            event,
            Event::InternalWorker { worker, event }
                if worker.session_id == session_id
                    && matches!(worker.kind, InternalWorkerKind::Service { ref kind } if kind == "compaction")
                    && matches!(*event, Event::TextDone { ref text } if text == "summary candidate")
        ));
        let snapshots = registry.internal_worker_snapshots();
        assert_eq!(snapshots.len(), 1);
        assert!(matches!(
            snapshots[0].worker.kind,
            InternalWorkerKind::Service { ref kind } if kind == "compaction"
        ));
        assert!(registry.remove_service(&session_id).unwrap());
        let removed = tokio::time::timeout(Duration::from_secs(1), parent_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            removed,
            Event::InternalWorkerRemoved { worker }
                if worker.session_id == session_id
        ));
        assert!(registry.internal_worker_snapshots().is_empty());
    }

    #[tokio::test]
    async fn service_private_internal_output_is_never_disclosed() {
        let registry = registry();
        let (parent_tx, mut parent_rx) = broadcast::channel(16);
        registry.attach_parent_protocol(parent_tx, "parent-session".into());
        let (record, child_tx) =
            record("memory-helper", InternalWorkerVisibility::ServicePrivate).await;
        registry
            .internal_records
            .lock()
            .unwrap()
            .push(record.clone());
        registry.start_protocol_forwarding(record);
        let _ = child_tx.send(Event::TextDone {
            text: "private".into(),
        });

        assert!(
            tokio::time::timeout(Duration::from_millis(50), parent_rx.recv())
                .await
                .is_err()
        );
        assert!(registry.internal_worker_snapshots().is_empty());
    }

    fn install_record(registry: &SpawnedWorkerRegistry, record: InternalSpawnedWorkerRecord) {
        registry
            .internal_names
            .lock()
            .unwrap()
            .insert(record.worker_name.clone());
        registry.internal_records.lock().unwrap().push(record);
    }

    #[tokio::test]
    async fn stop_removes_internal_worker_and_returns_bounded_summary() {
        let registry = registry();
        let (parent_tx, mut parent_rx) = broadcast::channel(32);
        registry.attach_parent_protocol(parent_tx, "parent-session".into());
        let tracker = tools::Tracker::new();
        tracker.record_change(12, 4);
        let (mut record, _events) = record("child", InternalWorkerVisibility::ParentClient).await;
        record.change_tracker = Some(tracker);
        for (index, name) in ["Read", "Read", "Grep"].into_iter().enumerate() {
            record
                .session
                .publish_test_entry(LogEntry::AnnotatedAssistantItem {
                    ts: index as u64,
                    entry: crate::session_history::test_logged_history_entry(
                        LoggedItem::ToolCall {
                            call_id: format!("call-{index}"),
                            name: name.to_string(),
                            arguments: "{}".to_string(),
                            call_index: None,
                            execution_id: None,
                            status: None,
                        },
                    ),
                });
        }
        registry.start_protocol_forwarding(record.clone());
        install_record(&registry, record);

        let summary = registry.remove_internal("child").await.unwrap().unwrap();

        assert_eq!(summary.display_name, "child");
        assert_eq!(summary.outcome, SubWorkerFinalOutcome::Done);
        assert_eq!(
            summary.tool_counts,
            vec![
                SubWorkerToolCount {
                    name: "Read".to_string(),
                    count: 2,
                },
                SubWorkerToolCount {
                    name: "Grep".to_string(),
                    count: 1,
                },
            ]
        );
        assert_eq!(
            summary.change_stat,
            Some(SubWorkerChangeStat {
                added: 12,
                deleted: 4,
                source: "tracked_write_edit_tools".to_string(),
            })
        );
        assert!(registry.get_internal("child").is_none());
        loop {
            if let Event::InternalWorkerRemoved { worker } = parent_rx.recv().await.unwrap() {
                assert_eq!(worker.session_id, summary.session_id);
                break;
            }
        }
        assert!(registry.remove_internal("child").await.unwrap().is_none());
        while let Ok(Ok(event)) =
            tokio::time::timeout(Duration::from_millis(20), parent_rx.recv()).await
        {
            assert!(!matches!(event, Event::InternalWorkerRemoved { .. }));
            assert!(!matches!(event, Event::InternalWorker { .. }));
        }
    }

    #[tokio::test]
    async fn parent_shutdown_stops_all_internal_workers_before_returning() {
        let registry = registry();
        for name in ["first", "second"] {
            let (record, _events) = record(name, InternalWorkerVisibility::ParentClient).await;
            record.session.force_status(WorkerStatus::Running);
            install_record(&registry, record);
        }

        registry.shutdown_internal().await.unwrap();

        assert!(registry.list_internal().is_empty());
        assert!(registry.get_internal("first").is_none());
        assert!(registry.get_internal("second").is_none());
    }

    #[tokio::test]
    async fn shutdown_rejects_new_reservations_until_reopened() {
        let registry = registry();
        registry.shutdown_internal().await.unwrap();
        assert!(registry.reserve_internal_name("late-child".into()).is_err());

        registry.reopen_internal();
        let reservation = registry.reserve_internal_name("late-child".into()).unwrap();
        drop(reservation);
    }

    #[tokio::test]
    async fn concurrent_commit_and_shutdown_leave_no_live_internal_worker() {
        let registry = registry();
        let reservation = registry
            .reserve_internal_name("racing-child".into())
            .unwrap();
        let (record, _events) =
            record("racing-child", InternalWorkerVisibility::ParentClient).await;
        let scope = record.workdir_tool_scope.clone();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let commit_barrier = barrier.clone();
        let commit = tokio::spawn(async move {
            commit_barrier.wait().await;
            reservation.commit(record).await
        });
        let shutdown_registry = registry.clone();
        let shutdown = tokio::spawn(async move {
            barrier.wait().await;
            shutdown_registry.shutdown_internal().await
        });

        let commit = commit.await.unwrap();
        shutdown.await.unwrap().unwrap();
        if let Err(error) = commit {
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        }

        assert!(registry.list_internal().is_empty());
        assert!(!scope.is_active());
    }

    #[tokio::test]
    async fn shutdown_fences_a_reservation_that_has_not_committed() {
        let registry = registry();
        let reservation = registry
            .reserve_internal_name("racing-child".into())
            .unwrap();
        let (record, _events) =
            record("racing-child", InternalWorkerVisibility::ParentClient).await;

        let mut shutdown = {
            let registry = registry.clone();
            tokio::spawn(async move { registry.shutdown_internal().await })
        };
        while !registry.internal_shutting_down.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut shutdown)
                .await
                .is_err(),
            "shutdown must wait for the pending spawn to roll back"
        );
        let error = reservation.commit(record).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        shutdown.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn cancelled_creation_keeps_cleanup_owned_until_shutdown_drains_it() {
        let registry = registry();
        let (record, _events) =
            record("cancelled-child", InternalWorkerVisibility::ParentClient).await;
        let session = record.session.clone();
        let scope = record.workdir_tool_scope.clone();
        let (ready, reached) = tokio::sync::oneshot::channel();
        let creation_registry = registry.clone();
        let creation = tokio::spawn(async move {
            let mut reservation = creation_registry
                .reserve_internal_name("cancelled-child".into())
                .unwrap();
            reservation.own_child(record);
            ready.send(()).unwrap();
            std::future::pending::<()>().await;
            drop(reservation);
        });
        reached.await.unwrap();
        creation.abort();
        assert!(creation.await.unwrap_err().is_cancelled());
        tokio::time::timeout(Duration::from_secs(5), registry.shutdown_internal())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(session.status(), WorkerStatus::Stopped);
        assert!(!scope.is_active());
        assert!(registry.list_internal().is_empty());
        registry.reopen_internal();
        drop(
            registry
                .reserve_internal_name("cancelled-child".into())
                .unwrap(),
        );
    }

    #[tokio::test]
    async fn rejected_spawn_cleanup_failure_keeps_shutdown_failed_closed() {
        let registry = registry();
        let reservation = registry
            .reserve_internal_name("cleanup-failure".into())
            .unwrap();
        let (record, _events) =
            record("cleanup-failure", InternalWorkerVisibility::ParentClient).await;
        record.session.force_stop_failure();
        let shutdown = {
            let registry = registry.clone();
            tokio::spawn(async move { registry.shutdown_internal().await })
        };
        while !registry.internal_shutting_down.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }

        let error = reservation.commit(record).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("stop unpublished Internal SubWorker")
        );
        let shutdown_error = shutdown.await.unwrap().unwrap_err();
        assert!(
            shutdown_error
                .to_string()
                .contains("failed cleanup during shutdown")
        );
        assert!(registry.internal_shutting_down.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn shutdown_recursively_stops_grandchildren_before_parent_scope_release() {
        let registry = registry();
        let (child, _child_events) = record("child", InternalWorkerVisibility::ParentClient).await;
        let child_registry = child.child_registry.clone();
        let (grandchild, _grandchild_events) =
            record("grandchild", InternalWorkerVisibility::ParentClient).await;
        let grandchild_scope = grandchild.workdir_tool_scope.clone();
        install_record(&child_registry, grandchild);
        install_record(&registry, child);

        registry.shutdown_internal().await.unwrap();

        assert!(registry.list_internal().is_empty());
        assert!(child_registry.list_internal().is_empty());
        assert!(!grandchild_scope.is_active());
    }

    #[tokio::test]
    async fn running_worker_is_stopped_before_removal() {
        let registry = registry();
        let (record, _events) = record("running", InternalWorkerVisibility::ParentClient).await;
        record.session.force_status(WorkerStatus::Running);
        install_record(&registry, record);

        let summary = registry.remove_internal("running").await.unwrap().unwrap();

        assert_eq!(summary.outcome, SubWorkerFinalOutcome::Done);
        assert!(registry.get_internal("running").is_none());
    }

    #[tokio::test]
    async fn stop_failure_keeps_registry_and_emits_no_removal() {
        let registry = registry();
        let (parent_tx, mut parent_rx) = broadcast::channel(8);
        registry.attach_parent_protocol(parent_tx, "parent-session".into());
        let (record, _events) = record("child", InternalWorkerVisibility::ParentClient).await;
        record.session.force_stop_failure();
        install_record(&registry, record);

        let error = registry.remove_internal("child").await.unwrap_err();

        assert!(error.to_string().contains("unavailable"));
        assert!(registry.get_internal("child").is_some());
        assert!(matches!(
            parent_rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn read_only_summary_omits_unavailable_change_stat() {
        let tracker = tools::Tracker::new();
        let (mut record, _events) = record("reader", InternalWorkerVisibility::ParentClient).await;
        record.change_tracker = Some(tracker);

        assert_eq!(record.stop_summary().change_stat, None);
    }
}

#[cfg(any(test, feature = "test-support"))]
#[path = "registry_observation_fixture.rs"]
pub mod observation_fixture;
