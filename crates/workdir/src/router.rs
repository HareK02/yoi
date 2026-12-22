//! Live session routing through Worker-local aliases.
//!
//! Pins targets by alias and connection generation, not provider Workdir IDs or display names.
//! Reusing an alias on detach/reattach does not direct old observations, read history, or operations
//! to the new connection. Routed operations retain active-operation accounting coordinated with
//! begin/finish/cancel-detach. Detach ends a session connection; it does not delete Workdirs or files.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::{
    CheckedFilesystemCapacityRequest, CommandEvent, CommandHandle, CommandOutput,
    CommandOutputRequest, CommandRequest, CommandSnapshot, CommandStatus, EditRequest, EditResult,
    FilesystemCapacityRequest, FilesystemCapacityResult, GlobRequest, GlobResult, GrepRequest,
    GrepResult, ListRequest, ListResult, ReadBytesRequest, ReadBytesResult, ReadRequest,
    ReadResult, StatRequest, StatResult, Workdir, WorkdirError, WorkdirScopeAuthorizationRequest,
    WorkdirScopeOverlapRequest, WorkdirSession, WorkdirSessionCapabilities, WorkdirSessionHandle,
    WriteRequest, WriteResult,
};

/// Stable Worker-local routing key for one attached Workdir.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct WorkdirAttachmentAlias(String);

impl WorkdirAttachmentAlias {
    pub fn new(value: impl Into<String>) -> Result<Self, WorkdirError> {
        let value = value.into();
        let valid = !value.is_empty()
            && value.len() <= 64
            && value.bytes().enumerate().all(|(index, byte)| match byte {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => true,
                b'_' | b'-' | b'.' => index > 0,
                _ => false,
            });
        if !valid {
            return Err(WorkdirError::InvalidArgument(
                "attachment alias must be 1-64 ASCII letters, digits, '.', '_' or '-', and start with a letter or digit"
                    .to_string(),
            ));
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for WorkdirAttachmentAlias {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

impl std::fmt::Display for WorkdirAttachmentAlias {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Stable machine-readable reason why a tool target could not be resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkdirRouteErrorCode {
    NoWorkdirAttached,
    TargetWorkdirRequired,
    UnknownTargetWorkdir,
}

/// Provider-neutral attachment routing failure returned before an operation starts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WorkdirRouteError {
    pub code: WorkdirRouteErrorCode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_workdir: Option<String>,
    pub available_aliases: Vec<String>,
}

impl std::fmt::Display for WorkdirRouteError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let encoded = serde_json::to_string(self).map_err(|_| std::fmt::Error)?;
        formatter.write_str(&encoded)
    }
}

impl std::error::Error for WorkdirRouteError {}

/// One attachment selected for a single tool invocation.
#[derive(Clone)]
pub struct ResolvedWorkdirSession {
    pub alias: WorkdirAttachmentAlias,
    pub generation: u64,
    pub session: WorkdirSessionHandle,
}

impl std::fmt::Debug for ResolvedWorkdirSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ResolvedWorkdirSession")
            .field("alias", &self.alias)
            .field("generation", &self.generation)
            .field("workdir", self.session.workdir())
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct RoutedSessionState {
    session: WorkdirSessionHandle,
    generation: u64,
    detached: AtomicBool,
    // Authoritative revocation is irreversible, even if an in-flight ordinary
    // detach later calls cancel_detach or fails provider close.
    revoked: AtomicBool,
    exclusive: AtomicBool,
    active_operations: AtomicUsize,
    active_commands: Mutex<HashSet<CommandHandle>>,
}

impl RoutedSessionState {
    fn enter(&self) -> Result<ActiveOperation<'_>, WorkdirError> {
        if self.revoked.load(Ordering::Acquire) || self.detached.load(Ordering::Acquire) {
            return Err(
                WorkdirError::Unavailable("Workdir attachment is detached".to_string())
                    .with_failure_reason(if self.revoked.load(Ordering::Acquire) {
                        crate::WorkdirFailureReason::AttachmentRevoked
                    } else {
                        crate::WorkdirFailureReason::AttachmentAdmissionClosed
                    }),
            );
        }
        if self.exclusive.load(Ordering::Acquire) {
            return Err(WorkdirError::Conflict(
                "Workdir has an exclusive operation".into(),
            ));
        }
        self.active_operations.fetch_add(1, Ordering::AcqRel);
        if self.exclusive.load(Ordering::Acquire) {
            self.active_operations.fetch_sub(1, Ordering::AcqRel);
            return Err(WorkdirError::Conflict(
                "Workdir has an exclusive operation".into(),
            ));
        }
        if self.revoked.load(Ordering::Acquire) || self.detached.load(Ordering::Acquire) {
            self.active_operations.fetch_sub(1, Ordering::AcqRel);
            return Err(
                WorkdirError::Unavailable("Workdir attachment is detaching".to_string())
                    .with_failure_reason(if self.revoked.load(Ordering::Acquire) {
                        crate::WorkdirFailureReason::AttachmentRevoked
                    } else {
                        crate::WorkdirFailureReason::AttachmentAdmissionClosed
                    }),
            );
        }
        Ok(ActiveOperation(self))
    }

    fn is_busy(&self) -> bool {
        if self.exclusive.load(Ordering::Acquire)
            || self.active_operations.load(Ordering::Acquire) != 0
        {
            return true;
        }
        self.reconcile_terminal_commands(&self.session.command_snapshot());
        !self
            .active_commands
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    async fn is_busy_for_detach(&self) -> bool {
        if self.active_operations.load(Ordering::Acquire) != 0 {
            return true;
        }
        self.reconcile_terminal_commands(&self.session.command_snapshot());
        let handles = self
            .active_commands
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        for handle in handles {
            match self.session.command_status(handle.clone()).await {
                Ok(status) => self.mark_terminal(&handle, status),
                Err(error)
                    if matches!(
                        error.classification_source(),
                        WorkdirError::UnknownCommand(_)
                    ) =>
                {
                    self.active_commands
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&handle);
                }
                Err(_) => {}
            }
        }
        self.active_operations.load(Ordering::Acquire) != 0
            || !self
                .active_commands
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
    }

    fn reconcile_terminal_commands(&self, snapshots: &[CommandSnapshot]) {
        let terminal = snapshots
            .iter()
            .filter(|snapshot| snapshot.status != CommandStatus::Running)
            .map(|snapshot| snapshot.command_id.as_str())
            .collect::<HashSet<_>>();
        if terminal.is_empty() {
            return;
        }
        self.active_commands
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|handle| !terminal.contains(handle.0.as_str()));
    }

    fn mark_terminal(&self, handle: &CommandHandle, status: CommandStatus) {
        if status != CommandStatus::Running {
            self.active_commands
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(handle);
        }
    }
}

/// Temporarily excludes routed reads, writes and commands on one connection.
/// This grants no filesystem or command authority. Hosts still authorize their
/// own operation and hold this guard through its actual provider completion.
#[derive(Debug)]
pub struct ExclusiveWorkdirOperation(Arc<RoutedSessionState>);

impl ExclusiveWorkdirOperation {
    /// Match the source pinned by this reservation, not a fresh alias lookup.
    /// Local metadata cannot override a connected Backend-owned lifetime.
    pub fn matches_attachment_source(
        &self,
        expected_workdir_id: &str,
        expected_connection_id: &str,
        local_materialization_matches: bool,
    ) -> bool {
        let state = &self.0;
        if state.revoked.load(Ordering::Acquire)
            || state.detached.load(Ordering::Acquire)
            || state.session.workdir().id().as_str() != expected_workdir_id
        {
            return false;
        }
        // The passive identity check must precede the Backend marker: a deferred
        // proxy must not open a source as a side effect of publication admission.
        match state.session.attachment_connection_id() {
            Some(connection_id) => {
                !expected_connection_id.is_empty()
                    && connection_id == expected_connection_id
                    && state.session.backend_owned_attachment_connection()
                        == Some(expected_connection_id)
            }
            None => local_materialization_matches,
        }
    }
}

impl Drop for ExclusiveWorkdirOperation {
    fn drop(&mut self) {
        self.0.exclusive.store(false, Ordering::Release);
    }
}

struct ActiveOperation<'a>(&'a RoutedSessionState);

impl Drop for ActiveOperation<'_> {
    fn drop(&mut self) {
        self.0.active_operations.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A session handle bound to one alias in a [`WorkdirSessionRouter`].
#[derive(Debug, Clone)]
pub struct RoutedWorkdirSession {
    state: Arc<RoutedSessionState>,
    view: Option<WorkdirSessionHandle>,
}

impl RoutedWorkdirSession {
    fn inner(&self) -> &WorkdirSessionHandle {
        self.view.as_ref().unwrap_or(&self.state.session)
    }
}

#[async_trait]
impl WorkdirSession for RoutedWorkdirSession {
    fn workdir(&self) -> &Workdir {
        self.inner().workdir()
    }

    fn capabilities(&self) -> WorkdirSessionCapabilities {
        self.inner().capabilities()
    }

    fn attachment_connection_id(&self) -> Option<&str> {
        self.inner().attachment_connection_id()
    }

    fn backend_owned_attachment_connection(&self) -> Option<&str> {
        // The router owns only a generation fence and optional coordinate view;
        // inspect the real source, never discard an authority wrapper below it.
        self.state.session.backend_owned_attachment_connection()
    }

    fn environment(&self) -> crate::WorkdirSessionEnvironment {
        self.inner().environment()
    }

    async fn authorize_scope_path(
        &self,
        request: WorkdirScopeAuthorizationRequest,
    ) -> Result<(), WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::AuthorizeScope,
            self.state.generation,
            async {
                let _active = self.state.enter()?;
                self.inner().authorize_scope_path(request).await
            },
        )
        .await
    }

    async fn scope_rules_overlap(
        &self,
        request: WorkdirScopeOverlapRequest,
    ) -> Result<bool, WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::ScopeRulesOverlap,
            self.state.generation,
            async {
                let _active = self.state.enter()?;
                self.inner().scope_rules_overlap(request).await
            },
        )
        .await
    }

    async fn checkout_search(
        &self,
        request: crate::CheckoutSearchRequest,
    ) -> Result<crate::CheckoutSearchResult, WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::CheckoutSearch,
            self.state.generation,
            async {
                let _active = self.state.enter()?;
                self.inner().checkout_search(request).await
            },
        )
        .await
    }

    async fn checkout_observe(
        &self,
        path: crate::WorkdirPath,
    ) -> Result<crate::CheckoutObservation, WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::CheckoutObserve,
            self.state.generation,
            async {
                let _active = self.state.enter()?;
                self.inner().checkout_observe(path).await
            },
        )
        .await
    }
    async fn checkout_execute(
        &self,
        request: crate::CheckoutRequest,
    ) -> Result<crate::CheckoutResult, WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::CheckoutExecute,
            self.state.generation,
            async {
                let _active = self.state.enter()?;
                self.inner().checkout_execute(request).await
            },
        )
        .await
    }

    async fn filesystem_capacity(
        &self,
        request: FilesystemCapacityRequest,
    ) -> Result<FilesystemCapacityResult, WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::FilesystemCapacity,
            self.state.generation,
            async {
                let _active = self.state.enter()?;
                self.inner().filesystem_capacity(request).await
            },
        )
        .await
    }

    async fn checked_filesystem_capacity(
        &self,
        request: CheckedFilesystemCapacityRequest,
    ) -> Result<FilesystemCapacityResult, WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::CheckedFilesystemCapacity,
            self.state.generation,
            async {
                let _active = self.state.enter()?;
                self.inner().checked_filesystem_capacity(request).await
            },
        )
        .await
    }

    async fn stat(&self, request: StatRequest) -> Result<StatResult, WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::Stat,
            self.state.generation,
            async {
                let _active = self.state.enter()?;
                self.inner().stat(request).await
            },
        )
        .await
    }

    async fn read(&self, request: ReadRequest) -> Result<ReadResult, WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::Read,
            self.state.generation,
            async {
                let _active = self.state.enter()?;
                self.inner().read(request).await
            },
        )
        .await
    }

    async fn read_bytes(&self, request: ReadBytesRequest) -> Result<ReadBytesResult, WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::ReadBytes,
            self.state.generation,
            async {
                let _active = self.state.enter()?;
                self.inner().read_bytes(request).await
            },
        )
        .await
    }

    async fn write(&self, request: WriteRequest) -> Result<WriteResult, WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::Write,
            self.state.generation,
            async {
                let _active = self.state.enter()?;
                self.inner().write(request).await
            },
        )
        .await
    }

    async fn edit(&self, request: EditRequest) -> Result<EditResult, WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::Edit,
            self.state.generation,
            async {
                let _active = self.state.enter()?;
                self.inner().edit(request).await
            },
        )
        .await
    }

    async fn list(&self, request: ListRequest) -> Result<ListResult, WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::List,
            self.state.generation,
            async {
                let _active = self.state.enter()?;
                self.inner().list(request).await
            },
        )
        .await
    }

    async fn glob(&self, request: GlobRequest) -> Result<GlobResult, WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::Glob,
            self.state.generation,
            async {
                let _active = self.state.enter()?;
                self.inner().glob(request).await
            },
        )
        .await
    }

    async fn grep(&self, request: GrepRequest) -> Result<GrepResult, WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::Grep,
            self.state.generation,
            async {
                let _active = self.state.enter()?;
                self.inner().grep(request).await
            },
        )
        .await
    }

    async fn start_command(&self, request: CommandRequest) -> Result<CommandHandle, WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::CommandStart,
            self.state.generation,
            async {
                let _active = self.state.enter()?;
                let handle = self.inner().start_command(request).await?;
                self.state
                    .active_commands
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(handle.clone());
                Ok(handle)
            },
        )
        .await
    }

    async fn command_status(&self, handle: CommandHandle) -> Result<CommandStatus, WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::CommandStatus,
            self.state.generation,
            async {
                let _active = self.state.enter()?;
                let status = self.inner().command_status(handle.clone()).await?;
                self.state.mark_terminal(&handle, status);
                Ok(status)
            },
        )
        .await
    }

    async fn command_output(
        &self,
        request: CommandOutputRequest,
    ) -> Result<CommandOutput, WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::CommandOutput,
            self.state.generation,
            async {
                let _active = self.state.enter()?;
                let handle = request.handle.clone();
                let output = self.inner().command_output(request).await?;
                if let Some(terminal) = &output.terminal {
                    self.state.mark_terminal(&handle, terminal.status);
                }
                Ok(output)
            },
        )
        .await
    }

    async fn cancel_command(&self, handle: CommandHandle) -> Result<(), WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::CommandCancel,
            self.state.generation,
            async {
                let _active = self.state.enter()?;
                self.inner().cancel_command(handle.clone()).await?;
                self.state
                    .active_commands
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&handle);
                Ok(())
            },
        )
        .await
    }

    fn subscribe_command_events(&self) -> Option<broadcast::Receiver<CommandEvent>> {
        self.inner().subscribe_command_events()
    }

    fn command_snapshot(&self) -> Vec<CommandSnapshot> {
        let snapshots = self.inner().command_snapshot();
        self.state.reconcile_terminal_commands(&snapshots);
        snapshots
    }

    async fn close(&self) -> Result<(), WorkdirError> {
        crate::diagnostic::operation(
            crate::failure::WorkdirFailureOperation::SessionClose,
            self.state.generation,
            async {
                if self.state.is_busy() {
                    return Err(WorkdirError::Conflict(
                        "Workdir attachment has active operations or commands".to_string(),
                    ));
                }
                self.inner().close().await
            },
        )
        .await
    }
}

/// Metadata supplied by the attachment owner when opening a live operation handle.
/// This is not authority: the Host must match it against the current durable attachment.
#[derive(Clone, Debug)]
pub struct WorkdirAttachmentSessionRequest {
    pub alias: WorkdirAttachmentAlias,
    pub working_directory_id: String,
    pub expected_connection_id: Option<String>,
    pub capabilities: WorkdirSessionCapabilities,
    pub environment: Option<crate::WorkdirSessionEnvironment>,
}

/// Host-owned construction of operation handles for one authenticated Worker.
/// Implementations revalidate attachment identity; callers never select a provider or transport.
pub trait WorkdirAttachmentSessionOpener: std::fmt::Debug + Send + Sync {
    fn open(
        &self,
        request: WorkdirAttachmentSessionRequest,
    ) -> Result<WorkdirSessionHandle, WorkdirError>;
}

/// Maps Worker-owned aliases to live provider sessions.
///
/// Issues a generation per connection to distinguish alias reuse. Coordinates active operation
/// and command accounting with detach; old connections never retarget new sessions.
/// Detach does not delete the Workdir.
#[derive(Debug, Default)]
pub struct WorkdirSessionRouter {
    sessions: RwLock<BTreeMap<WorkdirAttachmentAlias, Arc<RoutedSessionState>>>,
    next_generation: AtomicU64,
    coordinate_brokers: RwLock<BTreeMap<WorkdirAttachmentAlias, (u64, crate::WorkdirToolBroker)>>,
    attachment_opener: Option<Arc<dyn WorkdirAttachmentSessionOpener>>,
    // Owned by the live router, not a request future: dropping a transport must
    // not reopen routes whose external operation outcome is still unknown.
    reserved_change: Mutex<Option<ReservedRouteChange>>,
    // Last local release acknowledgement only; never a durable history.
    settled_change: Mutex<Option<SettledRouteChange>>,
}

#[derive(Debug)]
struct SettledRouteChange {
    request: String,
    alias: WorkdirAttachmentAlias,
    applied: bool,
    generation: Option<u64>,
}

#[derive(Debug)]
struct ReservedRouteChange {
    request: String,
    alias: WorkdirAttachmentAlias,
    expected_generation: Option<u64>,
    source: Option<(WorkdirSessionHandle, crate::WorkdirPath)>,
    old: Option<Arc<RoutedSessionState>>,
    _old_exclusive: Option<ExclusiveWorkdirOperation>,
    replacement: Option<(Arc<RoutedSessionState>, crate::WorkdirToolBroker)>,
    _replacement_exclusive: Option<ExclusiveWorkdirOperation>,
    admitted: bool,
    applied: bool,
    observation: Arc<()>,
}

// Only the future that installed this provisional entry may cancel it. The
// token also prevents a delayed drop from clearing a successor's reservation.
struct RouteAdmissionObservation<'a> {
    reserved: &'a Mutex<Option<ReservedRouteChange>>,
    token: Arc<()>,
}

impl Drop for RouteAdmissionObservation<'_> {
    fn drop(&mut self) {
        let Ok(mut reserved) = self.reserved.lock() else {
            return;
        };
        if reserved.as_ref().is_some_and(|change| {
            Arc::ptr_eq(&change.observation, &self.token) && !change.admitted && !change.applied
        }) {
            *reserved = None;
        }
    }
}

impl ReservedRouteChange {
    fn matches_current_route(
        &self,
        sessions: &BTreeMap<WorkdirAttachmentAlias, Arc<RoutedSessionState>>,
    ) -> bool {
        let expected = if self.applied {
            self.replacement.as_ref().map(|(state, _)| state)
        } else {
            self.old.as_ref()
        };
        match (sessions.get(&self.alias), expected) {
            (None, None) => true,
            (Some(current), Some(expected)) => {
                Arc::ptr_eq(current, expected)
                    && !current.detached.load(Ordering::Acquire)
                    && !current.revoked.load(Ordering::Acquire)
            }
            _ => false,
        }
    }
}

impl WorkdirSessionRouter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Supply the Host's Worker-bound opener before publishing this router.
    /// Delegated routers deliberately do not inherit it: their narrower sessions are supplied
    /// by the existing delegation broker, not reacquired from Workspace authority.
    pub fn with_attachment_opener(
        mut self,
        opener: Arc<dyn WorkdirAttachmentSessionOpener>,
    ) -> Self {
        self.attachment_opener = Some(opener);
        self
    }

    pub fn open_attachment(
        &self,
        request: WorkdirAttachmentSessionRequest,
    ) -> Result<WorkdirSessionHandle, WorkdirError> {
        self.attachment_opener
            .as_ref()
            .ok_or_else(|| {
                WorkdirError::Unavailable("Host Workdir attachment opener is unavailable".into())
            })?
            .open(request)
    }

    pub fn aliases(&self) -> Vec<WorkdirAttachmentAlias> {
        self.sessions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    pub fn capabilities(&self) -> WorkdirSessionCapabilities {
        self.sessions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .fold(WorkdirSessionCapabilities::EMPTY, |capabilities, state| {
                capabilities.union(state.session.capabilities())
            })
    }

    pub fn len(&self) -> usize {
        self.sessions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Resolve one model-visible target without exposing provider identity.
    ///
    /// Omission is accepted only for the unambiguous single-attachment case.
    /// Every error includes the current alias snapshot so callers can recover
    /// without consulting Workdir ids, display names, or transport metadata.
    pub fn resolve(
        &self,
        target_workdir: Option<&str>,
    ) -> Result<ResolvedWorkdirSession, WorkdirRouteError> {
        let sessions = self
            .sessions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let available_aliases = sessions
            .keys()
            .map(|alias| alias.as_str().to_owned())
            .collect::<Vec<_>>();
        let selected = match target_workdir {
            Some(target) => sessions
                .iter()
                .find(|(alias, _)| alias.as_str() == target)
                .map(|(alias, state)| (alias.clone(), state.clone()))
                .ok_or_else(|| WorkdirRouteError {
                    code: WorkdirRouteErrorCode::UnknownTargetWorkdir,
                    target_workdir: Some(target.to_owned()),
                    available_aliases: available_aliases.clone(),
                })?,
            None if sessions.is_empty() => {
                return Err(WorkdirRouteError {
                    code: WorkdirRouteErrorCode::NoWorkdirAttached,
                    target_workdir: None,
                    available_aliases,
                });
            }
            None if sessions.len() > 1 => {
                return Err(WorkdirRouteError {
                    code: WorkdirRouteErrorCode::TargetWorkdirRequired,
                    target_workdir: None,
                    available_aliases,
                });
            }
            None => {
                let (alias, state) = sessions
                    .first_key_value()
                    .expect("single attachment exists after cardinality checks");
                (alias.clone(), state.clone())
            }
        };
        Ok(ResolvedWorkdirSession {
            session: self.routed(&selected.0, selected.1.clone()),
            alias: selected.0,
            generation: selected.1.generation,
        })
    }

    /// Check the live per-Worker lease before opening a replacement source.
    /// An exact admitted retry keeps the source already pinned by this router.
    pub fn check_change_reservation(
        &self,
        request: &str,
        alias: &WorkdirAttachmentAlias,
        expected_generation: Option<u64>,
    ) -> Result<bool, WorkdirError> {
        let sessions = self.sessions.read().map_err(|_| {
            WorkdirError::Unavailable("Workdir attachment router is poisoned".into())
        })?;
        let reserved = self.reserved_change.lock().map_err(|_| {
            WorkdirError::Unavailable("Workdir change reservation is poisoned".into())
        })?;
        if let Some(change) = reserved.as_ref() {
            return if change.request == request
                && &change.alias == alias
                && change.expected_generation == expected_generation
                && change.admitted
                && change.matches_current_route(&sessions)
            {
                Ok(true)
            } else {
                Err(WorkdirError::Conflict(
                    "another Workdir change is reserved or admission is in progress".into(),
                ))
            };
        }
        if sessions.get(alias).map(|state| state.generation) != expected_generation {
            return Err(WorkdirError::Conflict(
                "Workdir connection generation changed".into(),
            ));
        }
        Ok(false)
    }

    /// Read the exact admitted lease and check that it still owns its route.
    /// An exact provisional observation is neither an admission nor absence.
    pub fn admitted_change_applied(&self, request: &str) -> Result<Option<bool>, WorkdirError> {
        let sessions = self.sessions.read().map_err(|_| {
            WorkdirError::Unavailable("Workdir attachment router is poisoned".into())
        })?;
        let reserved = self.reserved_change.lock().map_err(|_| {
            WorkdirError::Unavailable("Workdir change reservation is poisoned".into())
        })?;
        let Some(change) = reserved.as_ref().filter(|change| change.request == request) else {
            return Ok(None);
        };
        if !change.admitted {
            return Err(WorkdirError::Conflict(
                "exact Workdir admission is still in progress".into(),
            ));
        }
        if !change.matches_current_route(&sessions) {
            return Err(WorkdirError::Conflict(
                "admitted Workdir route is no longer current".into(),
            ));
        }
        Ok(Some(change.applied))
    }

    /// Reserve one exact live connection change without closing provider sessions.
    /// `None` expects a vacant alias. The caller supplies an authorized root-view
    /// session and its explicit tool cwd; this method creates no provider authority.
    /// Exact retries must retain the same source handle. Cancellation before
    /// admission releases only this provisional entry; admitted changes settle
    /// through the exact external outcome path.
    pub async fn reserve_change(
        &self,
        request: &str,
        alias: WorkdirAttachmentAlias,
        expected_generation: Option<u64>,
        source: Option<(WorkdirSessionHandle, crate::WorkdirPath)>,
    ) -> Result<(), WorkdirError> {
        if request.is_empty() {
            return Err(WorkdirError::InvalidArgument(
                "missing route change request".into(),
            ));
        }
        let (old, observation) = {
            let sessions = self.sessions.write().map_err(|_| {
                WorkdirError::Unavailable("Workdir attachment router is poisoned".into())
            })?;
            let mut reserved = self.reserved_change.lock().map_err(|_| {
                WorkdirError::Unavailable("Workdir change reservation is poisoned".into())
            })?;
            if let Some(change) = reserved.as_ref() {
                let same_source = match (&change.source, &source) {
                    (None, None) => true,
                    (Some((left, left_cwd)), Some((right, right_cwd))) => {
                        Arc::ptr_eq(left, right) && left_cwd == right_cwd
                    }
                    _ => false,
                };
                if change.request != request
                    || change.alias != alias
                    || change.expected_generation != expected_generation
                    || !same_source
                {
                    return Err(WorkdirError::Conflict(
                        "another exact Workdir change is reserved".into(),
                    ));
                }
                if change.admitted && change.matches_current_route(&sessions) {
                    return Ok(());
                }
                return Err(WorkdirError::Conflict(
                    "Workdir route admission is already in progress".into(),
                ));
            } else {
                let old = sessions.get(&alias).cloned();
                if old.as_ref().map(|state| state.generation) != expected_generation {
                    return Err(WorkdirError::Conflict(
                        "Workdir connection generation changed".into(),
                    ));
                }
                let old_exclusive = if let Some(state) = &old {
                    if state.revoked.load(Ordering::Acquire)
                        || state.detached.load(Ordering::Acquire)
                        || state
                            .exclusive
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                            .is_err()
                    {
                        return Err(WorkdirError::Conflict(
                            "Workdir connection is unavailable or reserved".into(),
                        ));
                    }
                    Some(ExclusiveWorkdirOperation(state.clone()))
                } else {
                    None
                };
                let replacement = if let Some((session, cwd)) = &source {
                    let state = Arc::new(RoutedSessionState {
                        session: session.clone(),
                        generation: self.next_generation.fetch_add(1, Ordering::AcqRel),
                        detached: AtomicBool::new(false),
                        revoked: AtomicBool::new(false),
                        exclusive: AtomicBool::new(true),
                        active_operations: AtomicUsize::new(0),
                        active_commands: Mutex::new(HashSet::new()),
                    });
                    let routed = Arc::new(RoutedWorkdirSession {
                        state: state.clone(),
                        view: None,
                    });
                    let broker = crate::WorkdirToolBroker::at_cwd(routed, cwd.clone())?;
                    Some((state, broker))
                } else {
                    None
                };
                let replacement_exclusive = replacement
                    .as_ref()
                    .map(|(state, _)| ExclusiveWorkdirOperation(state.clone()));
                let observation = Arc::new(());
                *reserved = Some(ReservedRouteChange {
                    observation: observation.clone(),
                    request: request.to_owned(),
                    alias,
                    expected_generation,
                    source,
                    old: old.clone(),
                    _old_exclusive: old_exclusive,
                    replacement,
                    _replacement_exclusive: replacement_exclusive,
                    admitted: false,
                    applied: false,
                });
                (old, observation)
            }
        };
        let observation = RouteAdmissionObservation {
            reserved: &self.reserved_change,
            token: observation,
        };
        // No synchronous mutex spans provider I/O. Dropping this future during
        // the check unwinds the provisional fence; it cannot release a lease.
        let busy = match old {
            Some(state) => state.is_busy_for_detach().await,
            None => false,
        };
        let mut reserved = self.reserved_change.lock().map_err(|_| {
            WorkdirError::Unavailable("Workdir change reservation is poisoned".into())
        })?;
        let change = reserved
            .as_mut()
            .filter(|change| {
                change.request == request && Arc::ptr_eq(&change.observation, &observation.token)
            })
            .ok_or_else(|| WorkdirError::Conflict("Workdir change reservation changed".into()))?;
        if change.admitted {
            return Ok(());
        }
        if busy {
            *reserved = None;
            return Err(WorkdirError::Conflict(
                "Workdir has active operations or commands".into(),
            ));
        }
        change.admitted = true;
        Ok(())
    }

    /// Publish a previously reserved route while keeping both old and new handles
    /// fenced. The Host releases only after the exact external result is known.
    pub fn apply_reserved_change(&self, request: &str) -> Result<Option<u64>, WorkdirError> {
        let mut sessions = self.sessions.write().map_err(|_| {
            WorkdirError::Unavailable("Workdir attachment router is poisoned".into())
        })?;
        let mut reserved = self.reserved_change.lock().map_err(|_| {
            WorkdirError::Unavailable("Workdir change reservation is poisoned".into())
        })?;
        if reserved.is_none() {
            let settled = self.settled_change.lock().map_err(|_| {
                WorkdirError::Unavailable("Workdir settlement acknowledgement is poisoned".into())
            })?;
            return settled
                .as_ref()
                .filter(|ack| {
                    let route = sessions.get(&ack.alias);
                    ack.request == request
                        && ack.applied
                        && route.map(|state| state.generation) == ack.generation
                        && route.is_none_or(|state| {
                            !state.detached.load(Ordering::Acquire)
                                && !state.revoked.load(Ordering::Acquire)
                        })
                })
                .map(|ack| ack.generation)
                .ok_or_else(|| {
                    WorkdirError::Conflict(
                        "exact live Workdir apply evidence is unavailable".into(),
                    )
                });
        }
        let change = reserved
            .as_mut()
            .filter(|change| change.request == request && change.admitted)
            .ok_or_else(|| {
                WorkdirError::Conflict("exact admitted Workdir change is unavailable".into())
            })?;
        if !change.matches_current_route(&sessions) {
            return Err(WorkdirError::Conflict(
                "admitted Workdir route is no longer current".into(),
            ));
        }
        if !change.applied {
            let mut brokers = self.coordinate_brokers.write().map_err(|_| {
                WorkdirError::Unavailable("Workdir coordinate broker map is poisoned".into())
            })?;
            if let Some(old) = &change.old {
                old.revoked.store(true, Ordering::Release);
            }
            sessions.remove(&change.alias);
            brokers.remove(&change.alias);
            if let Some((state, broker)) = &change.replacement {
                sessions.insert(change.alias.clone(), state.clone());
                brokers.insert(change.alias.clone(), (state.generation, broker.clone()));
            }
            change.applied = true;
        }
        Ok(change
            .replacement
            .as_ref()
            .map(|(state, _)| state.generation))
    }

    /// Settle only this exact owner and known apply/reject result. There is no
    /// timeout release: an unknown external outcome must retain the reservation.
    pub fn settle_reserved_change(&self, request: &str, applied: bool) -> Result<(), WorkdirError> {
        let mut reserved = self.reserved_change.lock().map_err(|_| {
            WorkdirError::Unavailable("Workdir change reservation is poisoned".into())
        })?;
        let mut settled = self.settled_change.lock().map_err(|_| {
            WorkdirError::Unavailable("Workdir settlement acknowledgement is poisoned".into())
        })?;
        let Some(change) = reserved.as_ref() else {
            return if settled
                .as_ref()
                .is_some_and(|ack| ack.request == request && ack.applied == applied)
            {
                Ok(())
            } else {
                Err(WorkdirError::Conflict(
                    "exact Workdir change is not reserved".into(),
                ))
            };
        };
        if change.request != request || !change.admitted || change.applied != applied {
            return Err(WorkdirError::Conflict(
                "Workdir change result is not reconciled".into(),
            ));
        }
        *settled = Some(SettledRouteChange {
            request: request.to_owned(),
            alias: change.alias.clone(),
            applied,
            generation: change
                .replacement
                .as_ref()
                .map(|(state, _)| state.generation),
        });
        *reserved = None;
        Ok(())
    }

    fn ensure_no_reserved_change(&self) -> Result<(), WorkdirError> {
        if self
            .reserved_change
            .lock()
            .map_err(|_| {
                WorkdirError::Unavailable("Workdir change reservation is poisoned".into())
            })?
            .is_some()
        {
            return Err(WorkdirError::Conflict(
                "an exact Workdir change remains reserved; reconcile its outcome".into(),
            ));
        }
        Ok(())
    }

    pub fn attach(
        &self,
        alias: WorkdirAttachmentAlias,
        session: WorkdirSessionHandle,
    ) -> Result<WorkdirSessionHandle, WorkdirError> {
        self.attach_with_cwd(alias, session, None)
    }

    fn attach_with_cwd(
        &self,
        alias: WorkdirAttachmentAlias,
        session: WorkdirSessionHandle,
        cwd: Option<crate::WorkdirPath>,
    ) -> Result<WorkdirSessionHandle, WorkdirError> {
        let mut sessions = self.sessions.write().map_err(|_| {
            WorkdirError::Unavailable("Workdir attachment router is poisoned".into())
        })?;
        self.ensure_no_reserved_change()?;
        if sessions.contains_key(&alias) {
            return Err(WorkdirError::Conflict(format!(
                "Workdir attachment alias \u{0060}{alias}\u{0060} already exists"
            )));
        }
        let state = Arc::new(RoutedSessionState {
            session,
            generation: self.next_generation.fetch_add(1, Ordering::AcqRel),
            detached: AtomicBool::new(false),
            revoked: AtomicBool::new(false),
            exclusive: AtomicBool::new(false),
            active_operations: AtomicUsize::new(0),
            active_commands: Mutex::new(HashSet::new()),
        });
        let view = if let Some(cwd) = cwd {
            let source = Arc::new(RoutedWorkdirSession {
                state: state.clone(),
                view: None,
            });
            let broker = crate::WorkdirToolBroker::at_cwd(source, cwd)?;
            let view = broker.tool_session();
            self.coordinate_brokers
                .write()
                .map_err(|_| {
                    WorkdirError::Unavailable("Workdir coordinate broker map is poisoned".into())
                })?
                .insert(alias.clone(), (state.generation, broker));
            Some(view)
        } else {
            None
        };
        sessions.insert(alias, state.clone());
        Ok(Arc::new(RoutedWorkdirSession { state, view }))
    }

    fn routed(
        &self,
        alias: &WorkdirAttachmentAlias,
        state: Arc<RoutedSessionState>,
    ) -> Arc<RoutedWorkdirSession> {
        let view = self
            .coordinate_broker(alias, state.generation)
            .map(|broker| broker.tool_session());
        Arc::new(RoutedWorkdirSession { state, view })
    }

    pub(crate) fn coordinate_broker(
        &self,
        alias: &WorkdirAttachmentAlias,
        generation: u64,
    ) -> Option<crate::WorkdirToolBroker> {
        self.coordinate_brokers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(alias)
            .filter(|(current, _)| *current == generation)
            .map(|(_, broker)| broker.clone())
    }

    /// Bind tool coordinates once while retaining root-coordinate delegation
    /// and provider authorization. Both views share the route's detach fence.
    pub fn attach_at_cwd(
        &self,
        alias: WorkdirAttachmentAlias,
        source: WorkdirSessionHandle,
        cwd: crate::WorkdirPath,
    ) -> Result<WorkdirSessionHandle, WorkdirError> {
        let cwd = crate::WorkdirPath::new(cwd.as_str())?;
        self.attach_with_cwd(alias, source, Some(cwd))
    }

    pub fn session(&self, alias: &WorkdirAttachmentAlias) -> Option<WorkdirSessionHandle> {
        self.sessions
            .read()
            .ok()?
            .get(alias)
            .cloned()
            .map(|state| self.routed(alias, state) as WorkdirSessionHandle)
    }

    /// Compatibility projection used only while filesystem tool schemas have no
    /// `target_workdir`: exactly one attachment is unambiguous; zero or multiple
    /// attachments expose no implicit primary.
    pub fn only_session(&self) -> Option<WorkdirSessionHandle> {
        let sessions = self.sessions.read().ok()?;
        if sessions.len() != 1 {
            return None;
        }
        sessions
            .first_key_value()
            .map(|(alias, state)| self.routed(alias, state.clone()) as WorkdirSessionHandle)
    }

    /// Compare the complete managed projection and exact live fence in one
    /// Router snapshot. Missing routes and weaker/stronger capabilities are
    /// discrepancies here, even though missing routes are allowed during Restore.
    pub fn managed_routes_match(
        &self,
        canonical: &[(WorkdirAttachmentAlias, String, WorkdirSessionCapabilities)],
        pending: Option<(&str, &WorkdirAttachmentAlias, Option<u64>, bool)>,
    ) -> Result<bool, WorkdirError> {
        let sessions = self.sessions.read().map_err(|_| {
            WorkdirError::Unavailable("Workdir attachment router is poisoned".into())
        })?;
        let reserved = self.reserved_change.lock().map_err(|_| {
            WorkdirError::Unavailable("Workdir change reservation is poisoned".into())
        })?;
        let fence_matches = match (pending, reserved.as_ref()) {
            (None, None) => true,
            (Some((request, alias, expected_generation, applied)), Some(change)) => {
                change.request == request
                    && &change.alias == alias
                    && change.expected_generation == expected_generation
                    && change.admitted
                    && change.applied == applied
                    && change.matches_current_route(&sessions)
            }
            _ => false,
        };
        Ok(fence_matches
            && sessions.len() == canonical.len()
            && canonical.iter().all(|(alias, id, capabilities)| {
                sessions.get(alias).is_some_and(|state| {
                    !state.revoked.load(Ordering::Acquire)
                        && !state.detached.load(Ordering::Acquire)
                        && state.session.workdir().id().as_str() == id
                        && state.session.capabilities() == *capabilities
                })
            }))
    }

    /// Observe only live routes, not a cached attachment record. Missing routes
    /// are allowed: attachment creation is owned by the explicit attach path.
    pub fn conforms_to(&self, desired: &[(WorkdirAttachmentAlias, String)]) -> bool {
        self.sessions.read().is_ok_and(|sessions| {
            sessions.iter().all(|(alias, state)| {
                !state.revoked.load(Ordering::Acquire)
                    && desired.iter().any(|(wanted_alias, id)| {
                        alias == wanted_alias && state.session.workdir().id().as_str() == id
                    })
            })
        })
    }

    /// Apply an authoritative removal after the resource owner has ended the
    /// provider connections. This is not ordinary detach: active handles are
    /// permanently fenced, without contacting the now-unavailable provider.
    /// The caller's generation fence protects the desired set; identity checks
    /// preserve a replacement Workdir reusing an old alias.
    /// A failed notice leaves the route fenced and registered for exact retry.
    pub fn revoke_absent(
        &self,
        desired: &[(WorkdirAttachmentAlias, String)],
        mut notice: impl FnMut(&WorkdirAttachmentAlias) -> Result<(), WorkdirError>,
    ) -> Result<(), WorkdirError> {
        let mut sessions = self.sessions.write().map_err(|_| {
            WorkdirError::Unavailable("Workdir attachment router is poisoned".into())
        })?;
        self.ensure_no_reserved_change()?;
        let removed = sessions
            .iter()
            .filter_map(|(alias, state)| {
                (!desired.iter().any(|(wanted_alias, id)| {
                    alias == wanted_alias && state.session.workdir().id().as_str() == id
                }))
                .then(|| alias.clone())
            })
            .collect::<Vec<_>>();
        // Fence all affected routes before any fallible notification persistence.
        for alias in &removed {
            sessions[alias].revoked.store(true, Ordering::Release);
        }
        for alias in removed {
            notice(&alias)?;
            sessions.remove(&alias);
            self.coordinate_brokers
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&alias);
        }
        Ok(())
    }

    pub fn can_detach(&self, alias: &WorkdirAttachmentAlias) -> Result<(), WorkdirError> {
        let state = self
            .sessions
            .read()
            .map_err(|_| {
                WorkdirError::Unavailable("Workdir attachment router is poisoned".to_string())
            })?
            .get(alias)
            .cloned()
            .ok_or_else(|| WorkdirError::NotFound(alias.as_str().into()))?;
        if state.detached.load(Ordering::Acquire) {
            return Err(WorkdirError::Unavailable(
                "Workdir attachment is already detaching".to_string(),
            ));
        }
        if state.is_busy() {
            return Err(WorkdirError::Conflict(format!(
                "Workdir attachment `{alias}` has active operations or commands"
            )));
        }
        Ok(())
    }

    /// Fence every existing routed handle before testing activity. An active
    /// command or operation makes this a non-waiting conflict. Cancellation
    /// during the provider status query releases the fence through RAII.
    pub async fn reserve_exclusive(
        &self,
        alias: &WorkdirAttachmentAlias,
    ) -> Result<ExclusiveWorkdirOperation, WorkdirError> {
        let state = self
            .sessions
            .read()
            .map_err(|_| WorkdirError::Unavailable("Workdir attachment router is poisoned".into()))?
            .get(alias)
            .cloned()
            .ok_or_else(|| WorkdirError::NotFound(alias.as_str().into()))?;
        if state
            .exclusive
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(WorkdirError::Conflict(
                "Workdir already has an exclusive operation".into(),
            ));
        }
        let guard = ExclusiveWorkdirOperation(state.clone());
        if state.detached.load(Ordering::Acquire) || state.is_busy_for_detach().await {
            return Err(WorkdirError::Conflict(
                "Workdir has active operations, commands or detachment".into(),
            ));
        }
        Ok(guard)
    }

    /// Atomically fence new operations before an external detach transaction begins.
    pub async fn begin_detach(&self, alias: &WorkdirAttachmentAlias) -> Result<(), WorkdirError> {
        let state = self
            .sessions
            .read()
            .map_err(|_| {
                WorkdirError::Unavailable("Workdir attachment router is poisoned".to_string())
            })?
            .get(alias)
            .cloned()
            .ok_or_else(|| WorkdirError::NotFound(alias.as_str().into()))?;
        if state.detached.swap(true, Ordering::AcqRel) {
            return Err(WorkdirError::Unavailable(
                "Workdir attachment is already detaching".to_string(),
            ));
        }
        if state.exclusive.load(Ordering::Acquire) || state.is_busy_for_detach().await {
            state.detached.store(false, Ordering::Release);
            return Err(WorkdirError::Conflict(format!(
                "Workdir attachment `{alias}` has active operations or commands"
            )));
        }
        Ok(())
    }

    /// Reopen a route after the external detach transaction failed before commit.
    pub fn cancel_detach(&self, alias: &WorkdirAttachmentAlias) {
        if let Ok(sessions) = self.sessions.read()
            && let Some(state) = sessions.get(alias)
        {
            state.detached.store(false, Ordering::Release);
        }
    }

    pub async fn finish_detach(
        &self,
        alias: &WorkdirAttachmentAlias,
    ) -> Result<WorkdirSessionHandle, WorkdirError> {
        let state = {
            let sessions = self.sessions.read().map_err(|_| {
                WorkdirError::Unavailable("Workdir attachment router is poisoned".to_string())
            })?;
            sessions
                .get(alias)
                .cloned()
                .ok_or_else(|| WorkdirError::NotFound(alias.as_str().into()))?
        };
        if !state.detached.load(Ordering::Acquire) {
            return Err(WorkdirError::Conflict(format!(
                "Workdir attachment `{alias}` was not prepared for detach"
            )));
        }
        if state.exclusive.load(Ordering::Acquire) || state.is_busy_for_detach().await {
            state.detached.store(false, Ordering::Release);
            return Err(WorkdirError::Conflict(format!(
                "Workdir attachment `{alias}` has active operations or commands"
            )));
        }
        if let Err(error) = state.session.close().await {
            state.detached.store(false, Ordering::Release);
            return Err(error);
        }
        let mut sessions = self.sessions.write().map_err(|_| {
            WorkdirError::Unavailable("Workdir attachment router is poisoned".to_string())
        })?;
        if sessions
            .get(alias)
            .is_some_and(|current| Arc::ptr_eq(current, &state))
        {
            sessions.remove(alias);
            self.coordinate_brokers
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(alias);
        }
        Ok(state.session.clone())
    }

    pub async fn detach(
        &self,
        alias: &WorkdirAttachmentAlias,
    ) -> Result<WorkdirSessionHandle, WorkdirError> {
        self.begin_detach(alias).await?;
        self.finish_detach(alias).await
    }

    /// Close every attachment during Worker shutdown or startup rollback.
    ///
    /// Unlike [`Self::detach`], lifecycle teardown is authoritative and delegates
    /// cancellation or draining of active commands to each provider session.
    pub async fn close_all(&self) -> Result<(), WorkdirError> {
        let aliases = self.aliases();
        for alias in aliases {
            let state = {
                let sessions = self.sessions.read().map_err(|_| {
                    WorkdirError::Unavailable("Workdir attachment router is poisoned".to_string())
                })?;
                sessions.get(&alias).cloned()
            };
            let Some(state) = state else {
                continue;
            };
            state.detached.store(true, Ordering::Release);
            if let Err(error) = state.session.close().await {
                state.detached.store(false, Ordering::Release);
                return Err(error);
            }
            let mut sessions = self.sessions.write().map_err(|_| {
                WorkdirError::Unavailable("Workdir attachment router is poisoned".to_string())
            })?;
            if sessions
                .get(&alias)
                .is_some_and(|current| Arc::ptr_eq(current, &state))
            {
                sessions.remove(&alias);
                self.coordinate_brokers
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&alias);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LocalWorkdirSession;
    use manifest::Scope;
    use tempfile::TempDir;

    #[derive(Debug)]
    struct IdentitySource {
        workdir: Workdir,
        connection: Option<&'static str>,
        backend: bool,
        block_command_status: bool,
    }

    macro_rules! identity_source {
        ($($name:ident($arg:ident: $input:ty) -> $output:ty;)*) => {
            #[async_trait::async_trait]
            impl WorkdirSession for IdentitySource {
                fn workdir(&self) -> &Workdir { &self.workdir }
                fn capabilities(&self) -> WorkdirSessionCapabilities { WorkdirSessionCapabilities::ALL }
                fn attachment_connection_id(&self) -> Option<&str> { self.connection }
                fn backend_owned_attachment_connection(&self) -> Option<&str> {
                    assert!(self.connection.is_some(), "must not open an unbound deferred source");
                    self.backend.then_some(self.connection.unwrap())
                }
                async fn command_status(&self, _: crate::CommandHandle) -> Result<crate::CommandStatus, WorkdirError> {
                    if self.block_command_status {
                        return std::future::pending().await;
                    }
                    Err(WorkdirError::UnsupportedOperation("command_status".into()))
                }
                $(async fn $name(&self, $arg: $input) -> Result<$output, WorkdirError> {
                    let _ = $arg;
                    Err(WorkdirError::UnsupportedOperation(stringify!($name).into()))
                })*
                async fn close(&self) -> Result<(), WorkdirError> { Ok(()) }
            }
        };
    }
    identity_source! {
        stat(request: crate::StatRequest) -> crate::StatResult;
        read(request: crate::ReadRequest) -> crate::ReadResult;
        write(request: crate::WriteRequest) -> crate::WriteResult;
        edit(request: crate::EditRequest) -> crate::EditResult;
        list(request: crate::ListRequest) -> crate::ListResult;
        glob(request: crate::GlobRequest) -> crate::GlobResult;
        grep(request: crate::GrepRequest) -> crate::GrepResult;
        start_command(request: crate::CommandRequest) -> crate::CommandHandle;
        command_output(request: crate::CommandOutputRequest) -> crate::CommandOutput;
        cancel_command(handle: crate::CommandHandle) -> ();
    }

    #[tokio::test]
    async fn exclusive_source_requires_exact_workdir_and_backend_connection() {
        for (connection, backend, local, expected) in [
            (Some("current"), true, false, true),
            (Some("old"), true, true, false),
            (Some("current"), false, true, false),
            (None, false, false, false),
            (None, false, true, true),
        ] {
            let router = WorkdirSessionRouter::new();
            let alias = WorkdirAttachmentAlias::new("source").unwrap();
            router
                .attach(
                    alias.clone(),
                    Arc::new(IdentitySource {
                        workdir: Workdir::new("wd"),
                        connection,
                        backend,
                        block_command_status: false,
                    }),
                )
                .unwrap();
            let lease = router.reserve_exclusive(&alias).await.unwrap();
            assert_eq!(
                lease.matches_attachment_source("wd", "current", local),
                expected
            );
            assert!(!lease.matches_attachment_source("other", "current", local));
        }
    }

    fn session(id: &str, dir: &TempDir) -> WorkdirSessionHandle {
        Arc::new(
            LocalWorkdirSession::materialized_bound(
                Workdir::new(id),
                dir.path().to_path_buf(),
                dir.path().to_path_buf(),
                manifest::SharedScope::new(Scope::writable(dir.path()).unwrap()),
                WorkdirSessionCapabilities::ALL,
            )
            .with_command_host(crate::CommandHost::unconfined())
            .unwrap(),
        )
    }

    #[tokio::test]
    async fn cancelling_observation_releases_only_the_provisional_route() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        let router = WorkdirSessionRouter::new();
        let alias = WorkdirAttachmentAlias::new("source").unwrap();
        router
            .attach(
                alias.clone(),
                Arc::new(IdentitySource {
                    workdir: Workdir::new("old"),
                    connection: None,
                    backend: false,
                    block_command_status: true,
                }),
            )
            .unwrap();
        let state = router.sessions.read().unwrap()[&alias].clone();
        let generation = Some(state.generation);
        state
            .active_commands
            .lock()
            .unwrap()
            .insert(crate::CommandHandle("blocked".into()));
        let mut reserve =
            Box::pin(router.reserve_change("original", alias.clone(), generation, None));
        assert!(matches!(
            reserve
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop())),
            Poll::Pending
        ));
        assert!(state.enter().is_err());
        assert!(router.admitted_change_applied("original").is_err());
        assert!(router.apply_reserved_change("original").is_err());
        drop(reserve);
        assert!(state.enter().is_ok());
        state.active_commands.lock().unwrap().clear();

        router
            .reserve_change("successor", alias.clone(), generation, None)
            .await
            .unwrap();
        assert!(router.settle_reserved_change("original", false).is_err());
        assert!(state.enter().is_err());
        assert_eq!(
            router.admitted_change_applied("successor").unwrap(),
            Some(false)
        );
        router.apply_reserved_change("successor").unwrap();
        assert!(router.is_empty());
        assert_eq!(
            router.admitted_change_applied("successor").unwrap(),
            Some(true)
        );
        assert!(router.settle_reserved_change("successor", false).is_err());
        router.settle_reserved_change("successor", true).unwrap();
        assert_eq!(router.admitted_change_applied("successor").unwrap(), None);
    }

    #[tokio::test]
    async fn managed_matching_checks_presence_capabilities_and_exact_apply_state() {
        use WorkdirSessionCapabilities as Caps;
        let root = TempDir::new().unwrap();
        let router = WorkdirSessionRouter::new();
        let alias = WorkdirAttachmentAlias::new("source").unwrap();
        let id = "same-workdir".to_owned();
        let old_set = [(alias.clone(), id.clone(), Caps::ALL)];
        let new_set = [(alias.clone(), id.clone(), Caps::READ_ONLY)];
        assert!(router.conforms_to(&[(alias.clone(), id.clone())]));
        assert!(!router.managed_routes_match(&old_set, None).unwrap());
        router.attach(alias.clone(), session(&id, &root)).unwrap();
        assert!(router.managed_routes_match(&old_set, None).unwrap());
        let generation = Some(router.resolve(Some("source")).unwrap().generation);
        let narrowed = Arc::new(LocalWorkdirSession::materialized_bound(
            Workdir::new(id.clone()),
            root.path().to_path_buf(),
            root.path().to_path_buf(),
            manifest::SharedScope::new(Scope::writable(root.path()).unwrap()),
            Caps::READ_ONLY,
        ));
        router
            .reserve_change(
                "narrow",
                alias.clone(),
                generation,
                Some((narrowed, crate::WorkdirPath::root())),
            )
            .await
            .unwrap();
        let fence = |applied| Some(("narrow", &alias, generation, applied));
        assert!(router.managed_routes_match(&old_set, fence(false)).unwrap());
        assert!(!router.managed_routes_match(&old_set, None).unwrap());
        assert!(
            !router
                .managed_routes_match(&old_set, Some(("narrow", &alias, None, false)))
                .unwrap()
        );
        router.apply_reserved_change("narrow").unwrap();
        assert!(router.conforms_to(&[(alias.clone(), id)]));
        assert!(!router.managed_routes_match(&old_set, fence(false)).unwrap());
        assert!(!router.managed_routes_match(&old_set, fence(true)).unwrap());
        assert!(router.managed_routes_match(&new_set, fence(true)).unwrap());
        router.settle_reserved_change("narrow", true).unwrap();
        assert!(router.managed_routes_match(&new_set, None).unwrap());
    }

    #[tokio::test]
    async fn reserved_change_preserves_exact_owner_cwd_and_issued_handle_fences() {
        let root = TempDir::new().unwrap();
        std::fs::create_dir(root.path().join("nested")).unwrap();
        let router = WorkdirSessionRouter::new();
        let alias = WorkdirAttachmentAlias::new("source").unwrap();
        let old = router.attach(alias.clone(), session("old", &root)).unwrap();
        let generation = router.resolve(Some("source")).unwrap().generation;
        let source = Some((
            session("new", &root),
            crate::WorkdirPath::new("nested").unwrap(),
        ));
        router
            .reserve_change("exact", alias.clone(), Some(generation), source.clone())
            .await
            .unwrap();
        router
            .reserve_change("exact", alias.clone(), Some(generation), source.clone())
            .await
            .unwrap();
        assert!(
            router
                .reserve_change("new-owner", alias.clone(), Some(generation), source.clone())
                .await
                .is_err()
        );
        assert!(
            router
                .revoke_absent(&[], |_| panic!("reserved route cannot be revoked"))
                .is_err()
        );
        assert!(router.settle_reserved_change("wrong-owner", false).is_err());
        let write = || WriteRequest {
            path: crate::WorkdirPath::new("marker").unwrap(),
            content: b"new".to_vec(),
            expected_hash: None,
        };
        assert!(old.write(write()).await.is_err());
        let new_generation = router.apply_reserved_change("exact").unwrap().unwrap();
        assert_ne!(new_generation, generation);
        assert_eq!(
            router.apply_reserved_change("exact").unwrap(),
            Some(new_generation)
        );
        let current = router.resolve(Some("source")).unwrap().session;
        assert_eq!(current.environment().cwd.as_str(), "nested");
        assert!(
            current.write(write()).await.is_err(),
            "unknown outcome remains fenced"
        );
        assert!(router.settle_reserved_change("exact", false).is_err());
        router.settle_reserved_change("exact", true).unwrap();
        router.settle_reserved_change("exact", true).unwrap();
        assert!(
            old.write(write()).await.is_err(),
            "issued old handles never follow a replacement"
        );
        current.write(write()).await.unwrap();
        assert_eq!(
            std::fs::read(root.path().join("nested/marker")).unwrap(),
            b"new"
        );
        assert!(!root.path().join("marker").exists());
    }

    #[tokio::test]
    async fn reserved_change_busy_and_stale_rejections_do_not_close_or_reopen_routes() {
        let root = TempDir::new().unwrap();
        let router = WorkdirSessionRouter::new();
        let alias = WorkdirAttachmentAlias::new("source").unwrap();
        let old = router.attach(alias.clone(), session("old", &root)).unwrap();
        let state = router.sessions.read().unwrap()[&alias].clone();
        assert!(
            router
                .reserve_change("stale", alias.clone(), Some(state.generation + 1), None)
                .await
                .is_err()
        );
        let active = state.enter().unwrap();
        assert!(
            router
                .reserve_change("busy", alias.clone(), Some(state.generation), None)
                .await
                .is_err()
        );
        drop(active);
        assert!(
            state.enter().is_ok(),
            "busy rejection must restore normal admission"
        );
        router
            .reserve_change("reject", alias.clone(), Some(state.generation), None)
            .await
            .unwrap();
        router.settle_reserved_change("reject", false).unwrap();
        assert!(state.enter().is_ok());
        router
            .reserve_change("remove", alias.clone(), Some(state.generation), None)
            .await
            .unwrap();
        router.apply_reserved_change("remove").unwrap();
        router.settle_reserved_change("remove", true).unwrap();
        assert!(router.is_empty());
        assert!(
            old.stat(StatRequest {
                path: crate::WorkdirPath::root()
            })
            .await
            .is_err()
        );
        router
            .reserve_change(
                "add",
                alias.clone(),
                None,
                Some((session("new", &root), crate::WorkdirPath::root())),
            )
            .await
            .unwrap();
        assert!(
            router
                .attach(alias.clone(), session("intruder", &root))
                .is_err()
        );
        router.apply_reserved_change("add").unwrap();
        router.settle_reserved_change("add", true).unwrap();
        assert_eq!(
            router
                .resolve(Some("source"))
                .unwrap()
                .session
                .workdir()
                .id()
                .as_str(),
            "new"
        );
    }

    #[tokio::test]
    async fn authoritative_removal_fences_busy_handles_and_preserves_reused_alias() {
        let root = TempDir::new().unwrap();
        std::fs::write(root.path().join("marker"), "old").unwrap();
        let router = WorkdirSessionRouter::new();
        let alias = WorkdirAttachmentAlias::new("source").unwrap();
        let old = router.attach(alias.clone(), session("old", &root)).unwrap();
        let state = router.sessions.read().unwrap()[&alias].clone();
        let busy = state.enter().unwrap();
        assert!(router.begin_detach(&alias).await.is_err());
        let mut notices = Vec::new();
        router
            .revoke_absent(&[], |alias| {
                notices.push(alias.clone());
                Ok(())
            })
            .unwrap();
        drop(busy);
        // A concurrent failed ordinary detach cannot reopen a revoked handle.
        state.detached.store(false, Ordering::Release);
        assert!(state.enter().is_err());
        assert!(
            old.stat(StatRequest {
                path: crate::WorkdirPath::new("marker").unwrap()
            })
            .await
            .is_err()
        );
        assert!(router.is_empty());
        router.attach(alias.clone(), session("new", &root)).unwrap();
        let desired = vec![(alias.clone(), "new".into())];
        router
            .revoke_absent(&desired, |_| panic!("replacement must not be notified"))
            .unwrap();
        assert!(router.conforms_to(&desired));
        assert_eq!(notices, vec![alias]);
        assert_eq!(
            router.only_session().unwrap().workdir().id().as_str(),
            "new"
        );
    }

    #[test]
    fn failed_revocation_notice_is_retryable_but_never_reopens_access() {
        let root = TempDir::new().unwrap();
        let router = WorkdirSessionRouter::new();
        let alias = WorkdirAttachmentAlias::new("source").unwrap();
        router.attach(alias.clone(), session("old", &root)).unwrap();
        assert!(
            router
                .revoke_absent(&[], |_| Err(WorkdirError::Unavailable(
                    "notice failed".into()
                )))
                .is_err()
        );
        assert!(!router.conforms_to(&[]));
        router.cancel_detach(&alias);
        assert!(router.sessions.read().unwrap()[&alias].enter().is_err());
        router.revoke_absent(&[], |_| Ok(())).unwrap();
        assert!(router.conforms_to(&[]));
        router
            .revoke_absent(&[], |_| panic!("duplicate notice"))
            .unwrap();
    }

    #[tokio::test]
    async fn reserved_change_fences_delegated_child_handles_without_retargeting_them() {
        use crate::{
            WorkdirPath as P, WorkdirToolBrokerRouter, WorkdirToolScope,
            WorkdirToolScopePermission, WorkdirToolScopeRule,
        };
        let root = TempDir::new().unwrap();
        std::fs::write(root.path().join("marker"), "old").unwrap();
        let router = Arc::new(WorkdirSessionRouter::new());
        let alias = WorkdirAttachmentAlias::new("source").unwrap();
        router.attach(alias.clone(), session("old", &root)).unwrap();
        let child = WorkdirToolBrokerRouter::new(router.clone())
            .scope(vec![(
                alias.clone(),
                WorkdirToolScope {
                    rules: vec![WorkdirToolScopeRule {
                        target: P::root(),
                        permission: WorkdirToolScopePermission::Read,
                        recursive: true,
                        symlink_policy: Default::default(),
                    }],
                    cwd: P::root(),
                    command: false,
                },
            )])
            .await
            .unwrap();
        let handle = child.session_router().resolve(None).unwrap().session;
        let stat = || StatRequest {
            path: P::new("marker").unwrap(),
        };
        handle.stat(stat()).await.unwrap();
        let generation = router.resolve(Some("source")).unwrap().generation;
        router
            .reserve_change(
                "replace",
                alias,
                Some(generation),
                Some((session("new", &root), P::root())),
            )
            .await
            .unwrap();
        assert!(handle.stat(stat()).await.is_err());
        router.apply_reserved_change("replace").unwrap();
        router.settle_reserved_change("replace", true).unwrap();
        assert!(handle.stat(stat()).await.is_err());
        router
            .resolve(Some("source"))
            .unwrap()
            .session
            .stat(stat())
            .await
            .unwrap();
        child.close().await.unwrap();
    }

    #[tokio::test]
    async fn authoritative_removal_fences_delegated_child_handles() {
        use crate::{
            WorkdirPath as P, WorkdirToolBrokerRouter, WorkdirToolScope,
            WorkdirToolScopePermission, WorkdirToolScopeRule,
        };
        let root = TempDir::new().unwrap();
        std::fs::write(root.path().join("marker"), "old").unwrap();
        let router = Arc::new(WorkdirSessionRouter::new());
        let alias = WorkdirAttachmentAlias::new("source").unwrap();
        router.attach(alias.clone(), session("old", &root)).unwrap();
        let child = WorkdirToolBrokerRouter::new(router.clone())
            .scope(vec![(
                alias.clone(),
                WorkdirToolScope {
                    rules: vec![WorkdirToolScopeRule {
                        target: P::new(".").unwrap(),
                        permission: WorkdirToolScopePermission::Read,
                        recursive: true,
                        symlink_policy: Default::default(),
                    }],
                    cwd: P::new(".").unwrap(),
                    command: false,
                },
            )])
            .await
            .unwrap();
        let handle = child.session_router().resolve(None).unwrap().session;
        let stat = || StatRequest {
            path: P::new("marker").unwrap(),
        };
        handle.stat(stat()).await.unwrap();
        router.revoke_absent(&[], |_| Ok(())).unwrap();
        assert!(handle.stat(stat()).await.is_err());
        router.attach(alias, session("new", &root)).unwrap();
        assert!(
            handle.stat(stat()).await.is_err(),
            "old child must not follow alias reuse"
        );
        router.only_session().unwrap().stat(stat()).await.unwrap();
    }

    #[tokio::test]
    async fn cwd_views_share_root_delegation_leases_and_attachment_fences() {
        use crate::{
            WorkdirPath as P, WorkdirToolBrokerRouter, WorkdirToolScope,
            WorkdirToolScopePermission as Permission, WorkdirToolScopeRule,
        };
        let root = TempDir::new().unwrap();
        for directory in ["work", "other", "other/inside"] {
            std::fs::create_dir_all(root.path().join(directory)).unwrap();
            std::fs::write(root.path().join(directory).join("marker"), directory).unwrap();
        }
        let router = Arc::new(WorkdirSessionRouter::new());
        let alias = WorkdirAttachmentAlias::new("source").unwrap();
        let parent = router
            .attach_at_cwd(alias.clone(), session("wd", &root), P::new("work").unwrap())
            .unwrap();
        assert_eq!(parent.environment().cwd, P::new("work").unwrap());
        let request = |cwd: &str| WorkdirToolScope {
            rules: vec![WorkdirToolScopeRule {
                target: P::new(cwd).unwrap(),
                permission: Permission::Write,
                recursive: true,
                symlink_policy: Default::default(),
            }],
            cwd: P::new(cwd).unwrap(),
            command: false,
        };
        let brokers = WorkdirToolBrokerRouter::new(router.clone());
        // Declarations stay root-relative, not work/other.
        let child = brokers
            .scope(vec![(alias.clone(), request("other"))])
            .await
            .unwrap();
        let grandchild = child
            .broker_router()
            .scope(vec![(alias.clone(), request("other/inside"))])
            .await
            .unwrap();
        for (session, cwd) in [
            (parent.clone(), "work"),
            (
                child.session_router().resolve(None).unwrap().session,
                "other",
            ),
            (
                grandchild.session_router().resolve(None).unwrap().session,
                "other/inside",
            ),
        ] {
            assert_eq!(session.environment().cwd, P::new(cwd).unwrap());
            let result = session
                .read(ReadRequest {
                    path: P::new("marker").unwrap(),
                    offset: 0,
                    limit: 10,
                    max_bytes: 100,
                })
                .await
                .unwrap();
            assert_eq!(result.bytes, cwd.as_bytes());
            assert_eq!(result.path, P::new("marker").unwrap());
            assert_eq!(
                session
                    .stat(StatRequest {
                        path: P::new("marker").unwrap()
                    })
                    .await
                    .unwrap()
                    .path,
                P::new("marker").unwrap()
            );
        }
        // The model's tool view and delegation view share write-lease exclusion.
        let absolute = P::new_scoped(root.path().join("other/marker").to_str().unwrap()).unwrap();
        let denied = parent
            .write(WriteRequest {
                path: absolute,
                content: b"forbidden".to_vec(),
                expected_hash: None,
            })
            .await
            .unwrap_err();
        assert_eq!(
            denied.denial_reason(),
            Some(crate::WorkdirDenialReason::ChildWriteLeaseConflict)
        );
        let old_child = child.session_router().resolve(None).unwrap().session;
        router.begin_detach(&alias).await.unwrap();
        assert!(
            old_child
                .read(ReadRequest {
                    path: P::new("marker").unwrap(),
                    offset: 0,
                    limit: 10,
                    max_bytes: 100
                })
                .await
                .is_err()
        );
        router.cancel_detach(&alias);
        grandchild.close().await.unwrap();
        child.close().await.unwrap();
        router.detach(&alias).await.unwrap();
        router
            .attach_at_cwd(
                alias,
                session("replacement", &root),
                P::new("other").unwrap(),
            )
            .unwrap();
        assert_eq!(
            router.resolve(None).unwrap().session.environment().cwd,
            P::new("other").unwrap()
        );
        assert!(
            old_child
                .stat(StatRequest {
                    path: P::new("marker").unwrap()
                })
                .await
                .is_err()
        );
        router.close_all().await.unwrap();
    }

    #[tokio::test]
    async fn checkout_routes_use_active_operation_detach_fence_and_old_handles_stay_closed() {
        let root = TempDir::new().unwrap();
        std::fs::write(root.path().join("a"), "contents").unwrap();
        let router = WorkdirSessionRouter::new();
        let alias = WorkdirAttachmentAlias::new("checkout").unwrap();
        router.attach(alias.clone(), session("wd", &root)).unwrap();
        let old = router.resolve(Some("checkout")).unwrap().session;
        old.checkout_observe(crate::WorkdirPath::new("a").unwrap())
            .await
            .unwrap();
        let state = router.sessions.read().unwrap().get(&alias).unwrap().clone();
        let active = state.enter().unwrap();
        assert!(router.begin_detach(&alias).await.is_err());
        drop(active);
        router.detach(&alias).await.unwrap();
        assert!(
            old.checkout_observe(crate::WorkdirPath::new("a").unwrap())
                .await
                .is_err()
        );
        router.attach(alias, session("wd-new", &root)).unwrap();
        router
            .resolve(Some("checkout"))
            .unwrap()
            .session
            .checkout_observe(crate::WorkdirPath::new("a").unwrap())
            .await
            .unwrap();
        assert!(
            old.checkout_observe(crate::WorkdirPath::new("a").unwrap())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn exclusive_operation_fences_existing_handles_and_detachment_until_drop() {
        let root = TempDir::new().unwrap();
        std::fs::write(root.path().join("a"), "contents").unwrap();
        let router = WorkdirSessionRouter::new();
        let alias = WorkdirAttachmentAlias::new("checkout").unwrap();
        router.attach(alias.clone(), session("wd", &root)).unwrap();
        let old = router.resolve(Some("checkout")).unwrap().session;
        let lease = router.reserve_exclusive(&alias).await.unwrap();
        assert!(lease.matches_attachment_source("wd", "local", true));
        assert!(!lease.matches_attachment_source("other", "local", true));
        assert!(!lease.matches_attachment_source("wd", "local", false));
        assert!(router.reserve_exclusive(&alias).await.is_err());
        assert!(router.begin_detach(&alias).await.is_err());
        assert!(
            old.checkout_observe(crate::WorkdirPath::new("a").unwrap())
                .await
                .is_err()
        );
        assert!(
            old.start_command(CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                command: "printf forbidden".into(),
                timeout_secs: 5,
                cwd: crate::WorkdirPath::root(),
                tool_call_id: None,
            })
            .await
            .is_err()
        );
        drop(lease);
        old.checkout_observe(crate::WorkdirPath::new("a").unwrap())
            .await
            .unwrap();
        let command = old
            .start_command(CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                command: "sleep 30".into(),
                timeout_secs: 60,
                cwd: crate::WorkdirPath::root(),
                tool_call_id: None,
            })
            .await
            .unwrap();
        assert!(router.reserve_exclusive(&alias).await.is_err());
        old.cancel_command(command).await.unwrap();
        let lease = router.reserve_exclusive(&alias).await.unwrap();
        drop(lease);
        router.detach(&alias).await.unwrap();
    }

    #[tokio::test]
    async fn router_holds_multiple_aliases_without_implicit_primary() {
        let left = TempDir::new().unwrap();
        let right = TempDir::new().unwrap();
        let router = WorkdirSessionRouter::new();
        router
            .attach(
                WorkdirAttachmentAlias::new("left").unwrap(),
                session("wd-left", &left),
            )
            .unwrap();
        router
            .attach(
                WorkdirAttachmentAlias::new("right").unwrap(),
                session("wd-right", &right),
            )
            .unwrap();
        assert_eq!(
            router
                .aliases()
                .iter()
                .map(WorkdirAttachmentAlias::as_str)
                .collect::<Vec<_>>(),
            ["left", "right"]
        );
        assert!(router.only_session().is_none());
        let missing = router.resolve(None).unwrap_err();
        assert_eq!(missing.code, WorkdirRouteErrorCode::TargetWorkdirRequired);
        assert_eq!(missing.available_aliases, ["left", "right"]);
        assert_eq!(
            router
                .resolve(Some("right"))
                .unwrap()
                .session
                .workdir()
                .id()
                .as_str(),
            "wd-right"
        );
        let unknown = router.resolve(Some("display-name")).unwrap_err();
        assert_eq!(unknown.code, WorkdirRouteErrorCode::UnknownTargetWorkdir);
        assert_eq!(unknown.target_workdir.as_deref(), Some("display-name"));
        assert_eq!(unknown.available_aliases, ["left", "right"]);
        router.close_all().await.unwrap();
    }

    #[test]
    fn empty_router_returns_structured_no_attachment_error() {
        let error = WorkdirSessionRouter::new().resolve(None).unwrap_err();
        assert_eq!(error.code, WorkdirRouteErrorCode::NoWorkdirAttached);
        assert!(error.available_aliases.is_empty());
        assert_eq!(
            serde_json::to_value(error).unwrap(),
            serde_json::json!({
                "code": "no_workdir_attached",
                "available_aliases": []
            })
        );
    }

    #[tokio::test]
    async fn detach_allows_naturally_completed_command_without_final_poll() {
        let dir = TempDir::new().unwrap();
        let router = WorkdirSessionRouter::new();
        let alias = WorkdirAttachmentAlias::new("checkout").unwrap();
        let underlying = session("wd", &dir);
        let routed = router
            .attach(alias.clone(), Arc::clone(&underlying))
            .unwrap();
        let handle = routed
            .start_command(CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                command: "printf done".to_string(),
                timeout_secs: 5,

                cwd: crate::WorkdirPath::root(),

                tool_call_id: None,
            })
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let completed = underlying.command_snapshot().iter().any(|snapshot| {
                snapshot.command_id == handle.0 && snapshot.status != CommandStatus::Running
            });
            if completed {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        router.detach(&alias).await.unwrap();
        assert!(router.is_empty());
    }

    #[tokio::test]
    async fn lifecycle_close_all_closes_sessions_with_active_commands() {
        let dir = TempDir::new().unwrap();
        let router = WorkdirSessionRouter::new();
        let alias = WorkdirAttachmentAlias::new("checkout").unwrap();
        let underlying = session("wd", &dir);
        let routed = router.attach(alias, Arc::clone(&underlying)).unwrap();
        let handle = routed
            .start_command(CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                command: "sleep 30".to_string(),
                timeout_secs: 60,

                cwd: crate::WorkdirPath::root(),

                tool_call_id: None,
            })
            .await
            .unwrap();

        router.close_all().await.unwrap();

        assert!(router.is_empty());
        assert!(matches!(
            underlying.command_status(handle).await,
            Err(ref error) if matches!(error.classification_source(), WorkdirError::Unavailable(_))
        ));
    }

    #[tokio::test]
    async fn detach_rejects_active_command_until_cancelled() {
        let dir = TempDir::new().unwrap();
        let router = WorkdirSessionRouter::new();
        let alias = WorkdirAttachmentAlias::new("checkout").unwrap();
        let routed = router.attach(alias.clone(), session("wd", &dir)).unwrap();
        let handle = routed
            .start_command(CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                command: "sleep 30".to_string(),
                timeout_secs: 60,

                cwd: crate::WorkdirPath::root(),

                tool_call_id: None,
            })
            .await
            .unwrap();
        assert!(matches!(
            router.detach(&alias).await,
            Err(WorkdirError::Conflict(_))
        ));
        let generation = router.resolve(Some(alias.as_str())).unwrap().generation;
        assert!(matches!(
            router
                .reserve_change("busy-command", alias.clone(), Some(generation), None)
                .await,
            Err(WorkdirError::Conflict(_))
        ));
        assert_eq!(
            routed.command_status(handle.clone()).await.unwrap(),
            CommandStatus::Running,
            "management admission must not cancel an active command"
        );
        routed.cancel_command(handle).await.unwrap();
        router.detach(&alias).await.unwrap();
        assert!(router.is_empty());
    }
}
