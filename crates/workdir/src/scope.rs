//! Scope brokers and write leases that attenuate parent session authority.
//!
//! Checks provider capabilities, attachment ceilings, parent scopes, and delegated scopes per operation.
//! Child write leases protect their ranges from conflicting parent/sibling writes; commands require
//! explicit grants and writable scope. Cwd sets coordinate transformations, not wider authority.
//! Rejects operations when the provider cannot compare scopes.
//!
//! Close revokes new operations before awaiting command cleanup; write leases remain held while
//! cleanup is uncertain. Checkout search composes rule layers and output roots, checking visibility
//! provider-side before name enumeration, descent, or content reads. Returned coordinates are not
//! prefixed with cwd again.

#[cfg(test)]
use crate::command_test_support::CollectCommand as _;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use fs_operation::{
    EditRequest, EditResult, FsPath, GlobRequest, GlobResult, GrepRequest, GrepResult, ListRequest,
    ListResult, ReadBytesRequest, ReadBytesResult, ReadRequest, ReadResult, StatRequest,
    StatResult, WriteRequest, WriteResult,
};
use manifest::SymlinkPolicy;
use schemars::JsonSchema;
use tokio::sync::broadcast;

const MAX_SCOPED_COMMANDS: usize = 16;

use crate::{
    CommandEvent, CommandHandle, CommandOutput, CommandOutputRequest, CommandRequest,
    CommandSnapshot, CommandStatus, CommandStream, Workdir, WorkdirError, WorkdirSession,
    WorkdirSessionCapabilities, WorkdirSessionCapability, WorkdirSessionHandle,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkdirToolScopePermission {
    Read,
    Write,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkdirToolScopeRule {
    pub target: FsPath,
    pub permission: WorkdirToolScopePermission,
    pub recursive: bool,
    #[serde(default)]
    #[schemars(with = "String")]
    pub symlink_policy: SymlinkPolicy,
}

/// Provider-side check for one operation under an attenuated tool scope.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkdirScopeAuthorizationRequest {
    pub rules: Vec<WorkdirToolScopeRule>,
    pub path: FsPath,
    pub permission: WorkdirToolScopePermission,
}

/// Provider-side overlap comparison that keeps resolved host paths private.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkdirScopeOverlapRequest {
    pub left: WorkdirToolScopeRule,
    pub right: WorkdirToolScopeRule,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkdirToolScope {
    pub rules: Vec<WorkdirToolScopeRule>,
    pub cwd: FsPath,
    pub command: bool,
}

/// Broker mediating operations within parent provider and attachment ceilings.
///
/// Delegation only attenuates scope; cwd and command grants do not expand file authority.
/// Child write leases suppress conflicting writes and remain held if command cleanup on close
/// is uncertain.
#[derive(Clone)]
pub struct WorkdirToolBroker {
    authority: Arc<ScopedWorkdirSession>,
    session: WorkdirSessionHandle,
    event_forwarder: Option<Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>>,
}

impl std::fmt::Debug for WorkdirToolBroker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkdirToolBroker")
            .field("workdir", self.session.workdir())
            .field("capabilities", &self.session.capabilities())
            .finish_non_exhaustive()
    }
}

impl WorkdirToolBroker {
    /// Own the parent Worker's active session and mediate every scoped child operation.
    pub fn new(source: WorkdirSessionHandle) -> Self {
        let capabilities = source.capabilities();
        Self::with_capabilities(source, capabilities)
    }

    /// Set the tool coordinate base without changing provider authority.
    /// The input is relative to the source session's coordinates; delegation
    /// declarations retain their existing coordinate contract.
    pub fn at_cwd(source: WorkdirSessionHandle, cwd: FsPath) -> Result<Self, WorkdirError> {
        let cwd = FsPath::new(cwd.as_str())?;
        let capabilities = source.capabilities();
        Ok(Self::with_capabilities_and_cwd(
            source,
            capabilities,
            cwd,
            true,
        ))
    }

    /// Own a session behind an additional Backend-authored capability ceiling.
    /// The ceiling can only attenuate provider capabilities; it can never add one.
    pub fn with_capabilities(
        source: WorkdirSessionHandle,
        capabilities: WorkdirSessionCapabilities,
    ) -> Self {
        Self::with_capabilities_and_cwd(source, capabilities, FsPath::root(), true)
    }

    /// Borrow a policy-bearing source whose connection owner retains teardown.
    /// Closing this view cleans up its own commands/leases, never that source.
    pub fn borrowed_with_capabilities(
        source: WorkdirSessionHandle,
        capabilities: WorkdirSessionCapabilities,
    ) -> Self {
        Self::with_capabilities_and_cwd(source, capabilities, FsPath::root(), false)
    }

    fn with_capabilities_and_cwd(
        source: WorkdirSessionHandle,
        capabilities: WorkdirSessionCapabilities,
        cwd: FsPath,
        closes_source: bool,
    ) -> Self {
        let capabilities = source.capabilities().intersection(capabilities);
        let (command_events, _) = broadcast::channel(64);
        let authority = Arc::new_cyclic(|weak| ScopedWorkdirSession {
            self_ref: weak.clone(),
            command_starts: Mutex::new(HashMap::new()),
            source,
            cwd,
            scope: None,
            capabilities,
            validity: SessionValidity::root(),
            child_write_leases: Mutex::new(HashMap::new()),
            scope_lock: tokio::sync::Mutex::new(()),
            next_lease_id: AtomicU64::new(1),
            close_lock: Arc::new(tokio::sync::Mutex::new(())),
            owned_commands: Arc::new(Mutex::new(HashSet::new())),
            command_reads: Mutex::new(HashMap::new()),
            pending_command_events: Arc::new(Mutex::new(HashMap::new())),
            starting_tool_calls: Arc::new(Mutex::new(HashSet::new())),
            forwarded_starts: Arc::new(Mutex::new(HashSet::new())),
            forwarded_terminals: Arc::new(Mutex::new(HashSet::new())),
            command_events,
            closes_source,
            #[cfg(test)]
            command_start_gate: Mutex::new(None),
        });
        let event_forwarder = forward_owned_command_events(
            authority.source.subscribe_command_events(),
            authority.owned_commands.clone(),
            authority.pending_command_events.clone(),
            authority.starting_tool_calls.clone(),
            authority.forwarded_starts.clone(),
            authority.forwarded_terminals.clone(),
            authority.command_events.clone(),
        )
        .map(|handle| Arc::new(Mutex::new(Some(handle))));
        Self {
            session: authority.clone(),
            authority,
            event_forwarder,
        }
    }

    /// Session used only by tools registered by the owning Worker.
    pub fn tool_session(&self) -> WorkdirSessionHandle {
        self.session.clone()
    }

    /// Create a revocable, attenuated tool route without delegating a provider session.
    pub async fn scope(
        &self,
        request: WorkdirToolScope,
    ) -> Result<WorkdirScopeLease, WorkdirError> {
        self.authority.scope(request).await
    }
}

impl std::ops::Deref for WorkdirToolBroker {
    type Target = WorkdirSessionHandle;

    fn deref(&self) -> &Self::Target {
        &self.session
    }
}

pub struct WorkdirScopeLease {
    broker: WorkdirToolBroker,
    pub capabilities: WorkdirSessionCapabilities,
    validity: Arc<SessionValidity>,
    cleanup_pending: Arc<AtomicBool>,
    close_lock: Arc<tokio::sync::Mutex<()>>,
}

impl std::fmt::Debug for WorkdirScopeLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkdirScopeLease")
            .field("workdir", self.broker.session.workdir())
            .field("capabilities", &self.capabilities)
            .field("active", &self.is_active())
            .finish()
    }
}

impl WorkdirScopeLease {
    pub fn broker(&self) -> WorkdirToolBroker {
        self.broker.clone()
    }

    pub fn tool_session(&self) -> WorkdirSessionHandle {
        self.broker.tool_session()
    }

    pub async fn scope(
        &self,
        request: WorkdirToolScope,
    ) -> Result<WorkdirScopeLease, WorkdirError> {
        self.broker.scope(request).await
    }

    pub async fn close(&self) -> Result<(), WorkdirError> {
        let _close_guard = self.close_lock.lock().await;
        if !self.cleanup_pending.load(Ordering::Acquire) {
            return Ok(());
        }
        self.validity.active.store(false, Ordering::Release);
        // On failure retain cleanup_pending and the write lease for recovery.
        let mut first_error = self.broker.authority.recover_pending_starts().await.err();
        let command_ids = self
            .broker
            .authority
            .owned_commands
            .lock()
            .expect("scoped command set mutex poisoned")
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        for command_id in command_ids {
            let handle = CommandHandle(command_id.clone());
            let cancel = self
                .broker
                .authority
                .source
                .cancel_command(handle.clone())
                .await;
            let read_cursor = self
                .broker
                .authority
                .command_reads
                .lock()
                .expect("command cursor mutex poisoned")
                .entry(command_id.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(0)))
                .clone();
            let mut read_cursor = read_cursor.lock().await;
            let mut cursor = *read_cursor;
            let terminal = loop {
                let output = self
                    .broker
                    .authority
                    .source
                    .command_output(CommandOutputRequest {
                        handle: handle.clone(),
                        cursor,
                        limit: crate::MAX_COMMAND_READ_BYTES,
                        wait: true,
                    })
                    .await;
                match output {
                    Ok(output) => {
                        cursor = output.next_cursor;
                        *read_cursor = cursor;
                        if let Some(terminal) = output.terminal {
                            break Ok(terminal);
                        }
                    }
                    Err(error) => break Err(error),
                }
            };
            // Revocation can forbid reading remaining output while cancellation
            // and status reconciliation of an owned command remain permitted.
            // Do not restore output authority or fabricate a transport terminal.
            if let Err(error) = &terminal
                && matches!(error.classification_source(), WorkdirError::Denied(_))
            {
                let settled = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    loop {
                        match self
                            .broker
                            .authority
                            .source
                            .command_status(handle.clone())
                            .await?
                        {
                            CommandStatus::Running => {
                                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                            }
                            _ => return Ok::<(), WorkdirError>(()),
                        }
                    }
                })
                .await;
                if matches!(settled, Ok(Ok(()))) {
                    self.broker
                        .authority
                        .owned_commands
                        .lock()
                        .expect("scoped command set mutex poisoned")
                        .remove(&command_id);
                    continue;
                }
                // Unknown, inaccessible or still-running commands retain the
                // cleanup fence and the write lease for an explicit retry.
            }
            match (cancel, terminal) {
                (_, Ok(output)) => {
                    self.broker.authority.publish_terminal_if_missing(
                        &command_id,
                        output.status,
                        output.exit_code,
                        cursor,
                        "",
                    );
                    self.broker
                        .authority
                        .owned_commands
                        .lock()
                        .expect("scoped command set mutex poisoned")
                        .remove(&command_id);
                }
                (cancel, Err(error))
                    if matches!(
                        error.classification_source(),
                        WorkdirError::UnknownCommand(_)
                    ) && match &cancel {
                        Ok(()) => true,
                        Err(error) => matches!(
                            error.classification_source(),
                            WorkdirError::UnknownCommand(_)
                        ),
                    } =>
                {
                    self.broker.authority.publish_terminal_if_missing(
                        &command_id,
                        CommandStatus::Cancelled,
                        None,
                        0,
                        "",
                    );
                    self.broker
                        .authority
                        .owned_commands
                        .lock()
                        .expect("scoped command set mutex poisoned")
                        .remove(&command_id);
                }
                (Err(error), _) | (_, Err(error)) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        tokio::task::yield_now().await;
        self.finish_release();
        Ok(())
    }

    pub fn is_active(&self) -> bool {
        self.validity.is_active()
    }

    /// Revoke a scope whose owner has already terminalized every tool call.
    /// Use [`Self::close`] when commands may still be live.
    pub fn revoke(&self) {
        self.finish_release();
    }

    fn finish_release(&self) {
        self.validity.active.store(false, Ordering::Release);
        self.cleanup_pending.store(false, Ordering::Release);
        if let Some(forwarder) = &self.broker.event_forwarder
            && let Some(handle) = forwarder
                .lock()
                .expect("scoped command forwarder mutex poisoned")
                .take()
        {
            handle.abort();
        }
    }
}

impl std::ops::Deref for WorkdirScopeLease {
    type Target = WorkdirSessionHandle;

    fn deref(&self) -> &Self::Target {
        &self.broker.session
    }
}

impl Drop for WorkdirScopeLease {
    fn drop(&mut self) {
        self.finish_release();
    }
}

/// Alias-keyed parent authority used to attenuate one or more Workdir
/// attachments for an Internal SubWorker.
#[derive(Clone)]
pub struct WorkdirToolBrokerRouter {
    sessions: Arc<crate::WorkdirSessionRouter>,
    brokers: Arc<Mutex<BTreeMap<crate::WorkdirAttachmentAlias, (u64, WorkdirToolBroker)>>>,
}

impl std::fmt::Debug for WorkdirToolBrokerRouter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkdirToolBrokerRouter")
            .field("aliases", &self.sessions.aliases())
            .finish_non_exhaustive()
    }
}

impl WorkdirToolBrokerRouter {
    pub fn from_single(
        alias: crate::WorkdirAttachmentAlias,
        session: WorkdirSessionHandle,
    ) -> Result<Self, WorkdirError> {
        let sessions = Arc::new(crate::WorkdirSessionRouter::new());
        sessions.attach(alias, session)?;
        Ok(Self::new(sessions))
    }

    pub fn new(sessions: Arc<crate::WorkdirSessionRouter>) -> Self {
        Self {
            sessions,
            brokers: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    pub fn sessions(&self) -> Arc<crate::WorkdirSessionRouter> {
        self.sessions.clone()
    }

    pub fn resolve_alias(
        &self,
        target_workdir: Option<&str>,
    ) -> Result<crate::WorkdirAttachmentAlias, crate::WorkdirRouteError> {
        self.sessions
            .resolve(target_workdir)
            .map(|selected| selected.alias)
    }

    fn broker(
        &self,
        alias: &crate::WorkdirAttachmentAlias,
    ) -> Result<WorkdirToolBroker, WorkdirError> {
        let selected = self
            .sessions
            .resolve(Some(alias.as_str()))
            .map_err(|error| WorkdirError::InvalidArgument(error.to_string()))?;
        if let Some(broker) = self.sessions.coordinate_broker(alias, selected.generation) {
            return Ok(broker);
        }
        let mut brokers = self.brokers.lock().map_err(|_| {
            WorkdirError::Unavailable("Workdir tool broker router is poisoned".to_string())
        })?;
        if let Some((generation, broker)) = brokers.get(alias)
            && *generation == selected.generation
        {
            return Ok(broker.clone());
        }
        let broker = WorkdirToolBroker::new(selected.session);
        brokers.insert(alias.clone(), (selected.generation, broker.clone()));
        Ok(broker)
    }

    pub async fn scope(
        &self,
        targets: Vec<(crate::WorkdirAttachmentAlias, WorkdirToolScope)>,
    ) -> Result<WorkdirScopeLeaseSet, WorkdirError> {
        if targets.is_empty() {
            return Err(WorkdirError::InvalidArgument(
                "at least one Workdir attachment scope is required".to_string(),
            ));
        }
        let child_sessions = Arc::new(crate::WorkdirSessionRouter::new());
        let mut child_brokers = BTreeMap::new();
        let mut leases = Vec::with_capacity(targets.len());
        for (alias, request) in targets {
            if leases.iter().any(
                |(existing, _): &(crate::WorkdirAttachmentAlias, WorkdirScopeLease)| {
                    existing == &alias
                },
            ) {
                for (_, lease) in &leases {
                    let _ = lease.close().await;
                }
                return Err(WorkdirError::InvalidArgument(format!(
                    "duplicate Workdir attachment scope `{alias}`"
                )));
            }
            let lease = match self.broker(&alias)?.scope(request).await {
                Ok(lease) => lease,
                Err(error) => {
                    for (_, lease) in &leases {
                        let _ = lease.close().await;
                    }
                    return Err(error);
                }
            };
            if let Err(error) = child_sessions.attach(alias.clone(), lease.tool_session()) {
                let _ = lease.close().await;
                for (_, existing) in &leases {
                    let _ = existing.close().await;
                }
                return Err(error);
            }
            let child_generation = child_sessions
                .resolve(Some(alias.as_str()))
                .expect("newly attached child route resolves")
                .generation;
            child_brokers.insert(alias.clone(), (child_generation, lease.broker()));
            leases.push((alias, lease));
        }
        Ok(WorkdirScopeLeaseSet {
            broker_router: WorkdirToolBrokerRouter {
                sessions: child_sessions,
                brokers: Arc::new(Mutex::new(child_brokers)),
            },
            leases,
        })
    }
}

pub struct WorkdirScopeLeaseSet {
    broker_router: WorkdirToolBrokerRouter,
    leases: Vec<(crate::WorkdirAttachmentAlias, WorkdirScopeLease)>,
}

impl std::fmt::Debug for WorkdirScopeLeaseSet {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkdirScopeLeaseSet")
            .field(
                "aliases",
                &self
                    .leases
                    .iter()
                    .map(|(alias, _)| alias)
                    .collect::<Vec<_>>(),
            )
            .field("active", &self.is_active())
            .finish()
    }
}

impl WorkdirScopeLeaseSet {
    /// No delegation and no routed tools, for retained observations without execution.
    pub fn empty() -> Self {
        Self {
            broker_router: WorkdirToolBrokerRouter::new(Arc::new(
                crate::WorkdirSessionRouter::new(),
            )),
            leases: Vec::new(),
        }
    }

    pub fn from_single(
        alias: crate::WorkdirAttachmentAlias,
        lease: WorkdirScopeLease,
    ) -> Result<Self, WorkdirError> {
        let sessions = Arc::new(crate::WorkdirSessionRouter::new());
        sessions.attach(alias.clone(), lease.tool_session())?;
        let generation = sessions
            .resolve(Some(alias.as_str()))
            .expect("newly attached single route resolves")
            .generation;
        let brokers = BTreeMap::from([(alias.clone(), (generation, lease.broker()))]);
        Ok(Self {
            broker_router: WorkdirToolBrokerRouter {
                sessions,
                brokers: Arc::new(Mutex::new(brokers)),
            },
            leases: vec![(alias, lease)],
        })
    }

    pub fn broker_router(&self) -> WorkdirToolBrokerRouter {
        self.broker_router.clone()
    }

    pub fn session_router(&self) -> Arc<crate::WorkdirSessionRouter> {
        self.broker_router.sessions()
    }

    pub async fn close(&self) -> Result<(), WorkdirError> {
        let mut first_error = None;
        for (_, lease) in &self.leases {
            if let Err(error) = lease.close().await {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub fn is_active(&self) -> bool {
        !self.leases.is_empty() && self.leases.iter().all(|(_, lease)| lease.is_active())
    }

    pub fn revoke(&self) {
        for (_, lease) in &self.leases {
            lease.revoke();
        }
    }
}

#[derive(Debug)]
struct SessionValidity {
    active: AtomicBool,
    parent: Option<Arc<SessionValidity>>,
}

impl SessionValidity {
    fn root() -> Arc<Self> {
        Arc::new(Self {
            active: AtomicBool::new(true),
            parent: None,
        })
    }

    fn child(parent: Arc<Self>) -> Arc<Self> {
        Arc::new(Self {
            active: AtomicBool::new(true),
            parent: Some(parent),
        })
    }

    fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
            && self.parent.as_ref().is_none_or(|parent| parent.is_active())
    }
}

#[derive(Clone, Debug)]
struct ActiveWriteLease {
    validity: Weak<SessionValidity>,
    cleanup_pending: Weak<AtomicBool>,
    rules: Vec<WorkdirToolScopeRule>,
}

#[cfg(test)]
struct TestCommandStartGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[derive(Clone)]
struct ScopedCommandStart {
    original: CommandRequest,
    provider: CommandRequest,
    outcome: ScopedCommandStartOutcome,
}

#[derive(Clone)]
enum ScopedCommandStartOutcome {
    Pending,
    Accepted(CommandHandle),
    Rejected(Arc<WorkdirError>),
}

// Only explicit nonacceptance may be replayed without provider reconciliation.
// Generic I/O, availability and transport errors do not prove absence of effects.
fn definitive_start_rejection(error: &WorkdirError) -> Option<WorkdirError> {
    Some(match error {
        // A replayed rejection is a new observation, not the prior request's
        // diagnostic identity. The current caller supplies its own reference.
        WorkdirError::OperationContext { source, .. } => definitive_start_rejection(source)?,
        WorkdirError::HostAuthorizationContext { diagnostic, source }
            if diagnostic.is_consistent()
                && matches!(source.classification_source(), WorkdirError::Unavailable(_)) =>
        {
            // This adapter failure precedes provider dispatch. Do not leave a
            // pending start that close/recovery would resubmit to authorization.
            diagnostic.into_workdir_error()
        }
        WorkdirError::HostAuthorizationContext { diagnostic, source } => {
            WorkdirError::HostAuthorizationContext {
                diagnostic: *diagnostic,
                source: Box::new(definitive_start_rejection(source)?),
            }
        }
        WorkdirError::FailureContext { reason, source } => {
            definitive_start_rejection(source)?.with_failure_reason(*reason)
        }
        WorkdirError::DenialContext { reason, source } => WorkdirError::DenialContext {
            reason: *reason,
            source: Box::new(definitive_start_rejection(source)?),
        },
        WorkdirError::Denied(denial) => WorkdirError::Denied(denial.clone()),
        WorkdirError::SessionClosed => WorkdirError::SessionClosed,
        WorkdirError::NotDispatched => WorkdirError::NotDispatched,
        WorkdirError::Unsupported(capability) => WorkdirError::Unsupported(*capability),
        WorkdirError::UnsupportedOperation(message) => {
            WorkdirError::UnsupportedOperation(message.clone())
        }
        WorkdirError::InvalidPath(message) => WorkdirError::InvalidPath(message.clone()),
        WorkdirError::InvalidArgument(message) => WorkdirError::InvalidArgument(message.clone()),
        WorkdirError::Conflict(message) => WorkdirError::Conflict(message.clone()),
        WorkdirError::OutOfScope(path) => WorkdirError::OutOfScope(path.clone()),
        WorkdirError::ReadOnly(path) => WorkdirError::ReadOnly(path.clone()),
        WorkdirError::NotFound(path) => WorkdirError::NotFound(path.clone()),
        WorkdirError::RelativePath(path) => WorkdirError::RelativePath(path.clone()),
        WorkdirError::IsDirectory(path) => WorkdirError::IsDirectory(path.clone()),
        WorkdirError::BrokenSymlink { path, link, target } => WorkdirError::BrokenSymlink {
            path: path.clone(),
            link: link.clone(),
            target: target.clone(),
        },
        WorkdirError::SymlinkTargetIsDirectory { path, target } => {
            WorkdirError::SymlinkTargetIsDirectory {
                path: path.clone(),
                target: target.clone(),
            }
        }
        WorkdirError::SymlinkOutOfScope {
            path,
            target,
            required_permission,
        } => WorkdirError::SymlinkOutOfScope {
            path: path.clone(),
            target: target.clone(),
            required_permission,
        },
        _ => return None,
    })
}

fn unresolved_start_recovery(error: WorkdirError) -> WorkdirError {
    let unknown = WorkdirError::OutcomeUnknown(
        "prior command start remains unresolved; exact identity recovery failed".into(),
    );
    let unknown = match error.failure_reason() {
        Some(reason) => unknown.with_failure_reason(reason),
        None => unknown,
    };
    match error.operation_ref() {
        Some(reference) => unknown.with_operation_ref(reference),
        None => unknown,
    }
}

struct ScopedWorkdirSession {
    self_ref: Weak<ScopedWorkdirSession>,
    command_starts: Mutex<HashMap<String, ScopedCommandStart>>,
    source: WorkdirSessionHandle,
    cwd: FsPath,
    scope: Option<Vec<WorkdirToolScopeRule>>,
    capabilities: WorkdirSessionCapabilities,
    validity: Arc<SessionValidity>,
    child_write_leases: Mutex<HashMap<u64, ActiveWriteLease>>,
    scope_lock: tokio::sync::Mutex<()>,
    next_lease_id: AtomicU64,
    close_lock: Arc<tokio::sync::Mutex<()>>,
    // Live cleanup responsibility ends at terminal delivery. Read ownership is
    // retained separately so a lost terminal response can still be replayed.
    owned_commands: Arc<Mutex<HashSet<String>>>,
    // Starting commands prunes completed entries at the bounded replay ceiling;
    // current scope validity is still checked before every read or retry.
    command_reads: Mutex<HashMap<String, Arc<tokio::sync::Mutex<u64>>>>,
    pending_command_events: Arc<Mutex<HashMap<String, Vec<CommandEvent>>>>,
    starting_tool_calls: Arc<Mutex<HashSet<String>>>,
    forwarded_starts: Arc<Mutex<HashSet<String>>>,
    forwarded_terminals: Arc<Mutex<HashSet<String>>>,
    command_events: broadcast::Sender<CommandEvent>,
    closes_source: bool,
    #[cfg(test)]
    command_start_gate: Mutex<Option<Arc<TestCommandStartGate>>>,
}

impl std::fmt::Debug for ScopedWorkdirSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScopedWorkdirSession")
            .field("workdir", &self.source.workdir())
            .field("scope", &self.scope)
            .field("capabilities", &self.capabilities)
            .field("active", &self.validity.is_active())
            .finish_non_exhaustive()
    }
}

impl ScopedWorkdirSession {
    fn ensure_active(&self) -> Result<(), WorkdirError> {
        if self.validity.is_active() {
            Ok(())
        } else {
            Err(WorkdirError::SessionClosed)
        }
    }

    fn ensure_capability(
        &self,
        required: WorkdirSessionCapability,
        operation: &'static str,
    ) -> Result<(), WorkdirError> {
        self.ensure_active()?;
        if self.capabilities.supports(required) {
            Ok(())
        } else {
            Err(WorkdirError::denied(
                crate::WorkdirDenialReason::ScopedCapabilityDenied,
                format!("scoped Workdir tools do not permit {operation}"),
            ))
        }
    }

    fn ensure_path(
        &self,
        path: &FsPath,
        permission: WorkdirToolScopePermission,
    ) -> Result<(), WorkdirError> {
        self.ensure_active()?;
        if let Some(scope) = &self.scope {
            if !scope
                .iter()
                .any(|rule| rule_allows_path(rule, path, permission))
            {
                return Err(WorkdirError::denied(
                    crate::WorkdirDenialReason::LogicalScopeExceeded,
                    format!(
                        "logical workdir path `{path}` is outside the scoped {permission:?} scope"
                    ),
                ));
            }
        }
        Ok(())
    }

    fn resolve_path(&self, path: &FsPath) -> Result<FsPath, WorkdirError> {
        if self.cwd.as_str().is_empty() || Path::new(path.as_str()).is_absolute() {
            return Ok(path.clone());
        }
        let joined = Path::new(self.cwd.as_str()).join(path.as_str());
        let joined = joined.to_str().ok_or_else(|| {
            WorkdirError::denied(
                crate::WorkdirDenialReason::InvalidScopedPath,
                "logical Workdir path is not valid UTF-8",
            )
        })?;
        FsPath::new(joined).map_err(|error| {
            WorkdirError::denied(
                crate::WorkdirDenialReason::InvalidScopedPath,
                error.to_string(),
            )
        })
    }

    fn ensure_read(
        &self,
        path: &FsPath,
        capability: WorkdirSessionCapability,
    ) -> Result<(), WorkdirError> {
        self.ensure_capability(capability, "read operations")?;
        self.ensure_path(path, WorkdirToolScopePermission::Read)
    }

    fn ensure_write(
        &self,
        path: &FsPath,
        capability: WorkdirSessionCapability,
    ) -> Result<(), WorkdirError> {
        self.ensure_capability(capability, "write operations")?;
        self.ensure_path(path, WorkdirToolScopePermission::Write)
    }

    fn ensure_command(&self) -> Result<(), WorkdirError> {
        self.ensure_capability(WorkdirSessionCapability::Command, "command execution")
    }

    fn ensure_owned_command(&self, handle: &CommandHandle) -> Result<(), WorkdirError> {
        self.ensure_command()?;
        if self.scope.is_none()
            || self
                .owned_commands
                .lock()
                .expect("scoped command set mutex poisoned")
                .contains(&handle.0)
            || self
                .command_reads
                .lock()
                .expect("command cursor mutex poisoned")
                .contains_key(&handle.0)
        {
            Ok(())
        } else {
            Err(WorkdirError::UnknownCommand(handle.0.clone()))
        }
    }

    fn publish_terminal_if_missing(
        &self,
        command_id: &str,
        status: CommandStatus,
        exit_code: Option<i32>,
        offset: u64,
        fallback_output: &str,
    ) {
        let mut terminals = self
            .forwarded_terminals
            .lock()
            .expect("forwarded terminal command mutex poisoned");
        if !terminals.insert(command_id.to_string()) {
            return;
        }
        if !fallback_output.is_empty() {
            let _ = self.command_events.send(CommandEvent::Output {
                command_id: command_id.to_string(),
                stream: CommandStream::Stdout,
                start_offset: 0,
                end_offset: fallback_output.len() as u64,
                content: fallback_output.to_string(),
                observed_at_ms: unix_timestamp_ms(),
            });
        }
        let _ = self.command_events.send(CommandEvent::Terminal {
            command_id: command_id.to_string(),
            status,
            exit_code,
            stdout_end_offset: offset,
            stderr_end_offset: 0,
            observed_at_ms: unix_timestamp_ms(),
        });
    }

    async fn ensure_parent_write_available(&self, path: &FsPath) -> Result<(), WorkdirError> {
        let active_write_rules = {
            let mut leases = self
                .child_write_leases
                .lock()
                .expect("Workdir tool scope lease mutex poisoned");
            leases.retain(|_, lease| {
                lease
                    .validity
                    .upgrade()
                    .is_some_and(|validity| validity.is_active())
                    || lease
                        .cleanup_pending
                        .upgrade()
                        .is_some_and(|pending| pending.load(Ordering::Acquire))
            });
            leases
                .values()
                .flat_map(|lease| lease.rules.iter().cloned())
                .collect::<Vec<_>>()
        };
        let requested = WorkdirToolScopeRule {
            target: path.clone(),
            permission: WorkdirToolScopePermission::Write,
            recursive: false,
            symlink_policy: SymlinkPolicy::Resolved,
        };
        for active in active_write_rules {
            if self
                .source
                .scope_rules_overlap(WorkdirScopeOverlapRequest {
                    left: active,
                    right: requested.clone(),
                })
                .await?
            {
                return Err(WorkdirError::denied(
                    crate::WorkdirDenialReason::ChildWriteLeaseConflict,
                    format!("path `{path}` is leased to child Workdir tools"),
                ));
            }
        }
        Ok(())
    }

    async fn ensure_scope_targets_are_authorized(
        &self,
        rules: &[WorkdirToolScopeRule],
    ) -> Result<(), WorkdirError> {
        for rule in rules {
            self.source
                .authorize_scope_path(WorkdirScopeAuthorizationRequest {
                    rules: rules.to_vec(),
                    path: rule.target.clone(),
                    permission: rule.permission,
                })
                .await?;
        }
        Ok(())
    }

    async fn resolve_operation_path(
        &self,
        path: &FsPath,
        permission: WorkdirToolScopePermission,
    ) -> Result<FsPath, WorkdirError> {
        self.ensure_active()?;
        let resolved = self.resolve_path(path)?;
        if permission == WorkdirToolScopePermission::Write {
            self.ensure_parent_write_available(&resolved).await?;
        }
        if let Some(rules) = self.scope.as_ref() {
            self.source
                .authorize_scope_path(WorkdirScopeAuthorizationRequest {
                    rules: rules.clone(),
                    path: resolved.clone(),
                    permission,
                })
                .await?;
        }
        Ok(resolved)
    }

    fn validate_scope(
        &self,
        rules: &[WorkdirToolScopeRule],
        command: bool,
    ) -> Result<WorkdirSessionCapabilities, WorkdirError> {
        self.ensure_active()?;
        if rules.is_empty() {
            return Err(WorkdirError::denied(
                crate::WorkdirDenialReason::EmptyScope,
                "workdir tool scope requires at least one logical scope rule",
            ));
        }
        let writable = rules
            .iter()
            .any(|rule| rule.permission == WorkdirToolScopePermission::Write);
        if !self.capabilities.supports(WorkdirSessionCapability::Read)
            || (writable
                && (!self.capabilities.supports(WorkdirSessionCapability::Write)
                    || !self.capabilities.supports(WorkdirSessionCapability::Edit)))
        {
            return Err(WorkdirError::denied(
                crate::WorkdirDenialReason::ParentCapabilityDenied,
                "parent Workdir session cannot scope the requested capabilities",
            ));
        }
        if command {
            if !writable {
                return Err(WorkdirError::denied(
                    crate::WorkdirDenialReason::CommandRequiresWritableScope,
                    "command execution requires a writable scoped path",
                ));
            }
            if !self
                .capabilities
                .supports(WorkdirSessionCapability::Command)
            {
                return Err(WorkdirError::denied(
                    crate::WorkdirDenialReason::ParentCapabilityDenied,
                    "parent Workdir session does not support Command",
                ));
            }
        }
        for requested in rules {
            if let Some(scope) = &self.scope {
                if !scope
                    .iter()
                    .any(|parent| rule_contains_rule(parent, requested))
                {
                    return Err(WorkdirError::denied(
                        crate::WorkdirDenialReason::ParentScopeExceeded,
                        format!(
                            "logical workdir scope `{}` exceeds the parent tool scope",
                            requested.target
                        ),
                    ));
                }
            }
        }
        let mut delegated = vec![WorkdirSessionCapability::Read];
        for capability in [
            WorkdirSessionCapability::Glob,
            WorkdirSessionCapability::Grep,
        ] {
            if self.capabilities.supports(capability) {
                delegated.push(capability);
            }
        }
        if writable {
            delegated.push(WorkdirSessionCapability::Write);
            delegated.push(WorkdirSessionCapability::Edit);
        }
        if command {
            delegated.push(WorkdirSessionCapability::Command);
        }
        Ok(WorkdirSessionCapabilities::from_capabilities(delegated))
    }

    async fn scope(
        self: &Arc<Self>,
        request: WorkdirToolScope,
    ) -> Result<WorkdirScopeLease, WorkdirError> {
        let _scope_guard = self.scope_lock.lock().await;
        let capabilities = self.validate_scope(&request.rules, request.command)?;
        if !request
            .rules
            .iter()
            .any(|rule| rule_allows_path(rule, &request.cwd, WorkdirToolScopePermission::Read))
        {
            return Err(WorkdirError::denied(
                crate::WorkdirDenialReason::CwdOutsideReadableScope,
                format!(
                    "scoped tool cwd `{}` is outside the readable scope",
                    request.cwd
                ),
            ));
        }
        self.ensure_scope_targets_are_authorized(&request.rules)
            .await?;
        let validity = SessionValidity::child(self.validity.clone());
        let cleanup_pending = Arc::new(AtomicBool::new(true));
        let id = self.next_lease_id.fetch_add(1, Ordering::Relaxed);
        let write_rules = request
            .rules
            .iter()
            .filter(|rule| rule.permission == WorkdirToolScopePermission::Write)
            .cloned()
            .collect::<Vec<_>>();
        if !write_rules.is_empty() {
            let active_write_rules = {
                let mut leases = self
                    .child_write_leases
                    .lock()
                    .expect("Workdir tool scope lease mutex poisoned");
                leases.retain(|_, lease| {
                    lease
                        .validity
                        .upgrade()
                        .is_some_and(|validity| validity.is_active())
                        || lease
                            .cleanup_pending
                            .upgrade()
                            .is_some_and(|pending| pending.load(Ordering::Acquire))
                });
                leases
                    .values()
                    .flat_map(|lease| lease.rules.iter().cloned())
                    .collect::<Vec<_>>()
            };
            for requested in &write_rules {
                for active in &active_write_rules {
                    if self
                        .source
                        .scope_rules_overlap(WorkdirScopeOverlapRequest {
                            left: active.clone(),
                            right: requested.clone(),
                        })
                        .await?
                    {
                        return Err(WorkdirError::denied(
                            crate::WorkdirDenialReason::ChildWriteLeaseConflict,
                            format!(
                                "scoped write path `{}` overlaps an active child scope after provider resolution",
                                requested.target
                            ),
                        ));
                    }
                }
            }
            self.child_write_leases
                .lock()
                .expect("Workdir tool scope lease mutex poisoned")
                .insert(
                    id,
                    ActiveWriteLease {
                        validity: Arc::downgrade(&validity),
                        cleanup_pending: Arc::downgrade(&cleanup_pending),
                        rules: write_rules,
                    },
                );
        }
        let owned_commands = Arc::new(Mutex::new(HashSet::new()));
        let pending_command_events = Arc::new(Mutex::new(HashMap::new()));
        let starting_tool_calls = Arc::new(Mutex::new(HashSet::new()));
        let forwarded_starts = Arc::new(Mutex::new(HashSet::new()));
        let forwarded_terminals = Arc::new(Mutex::new(HashSet::new()));
        let (command_events, _) = broadcast::channel(64);
        let event_forwarder = forward_owned_command_events(
            self.source.subscribe_command_events(),
            owned_commands.clone(),
            pending_command_events.clone(),
            starting_tool_calls.clone(),
            forwarded_starts.clone(),
            forwarded_terminals.clone(),
            command_events.clone(),
        )
        .map(|handle| Arc::new(Mutex::new(Some(handle))));
        let close_lock = Arc::new(tokio::sync::Mutex::new(()));
        let child = Arc::new_cyclic(|weak| ScopedWorkdirSession {
            self_ref: weak.clone(),
            command_starts: Mutex::new(HashMap::new()),
            source: self.source.clone(),
            cwd: request.cwd,
            scope: Some(request.rules),
            capabilities,
            validity: validity.clone(),
            child_write_leases: Mutex::new(HashMap::new()),
            scope_lock: tokio::sync::Mutex::new(()),
            next_lease_id: AtomicU64::new(1),
            close_lock: close_lock.clone(),
            owned_commands,
            command_reads: Mutex::new(HashMap::new()),
            pending_command_events,
            starting_tool_calls,
            forwarded_starts,
            forwarded_terminals,
            command_events,
            closes_source: false,
            #[cfg(test)]
            command_start_gate: Mutex::new(None),
        });
        let broker = WorkdirToolBroker {
            session: child.clone(),
            authority: child,
            event_forwarder,
        };
        Ok(WorkdirScopeLease {
            broker,
            capabilities,
            validity,
            cleanup_pending,
            close_lock,
        })
    }
}

/// Forward an already authorized binary read in the coordinate system of the
/// next session. Verify the echoed path before restoring caller coordinates:
/// otherwise a valid hash for a different file would pass downstream checks.
pub async fn read_bytes_at_mapped_path(
    session: &dyn WorkdirSession,
    mut request: ReadBytesRequest,
    mapped_path: FsPath,
) -> Result<ReadBytesResult, WorkdirError> {
    let caller_path = std::mem::replace(&mut request.path, mapped_path.clone());
    let mut result = session.read_bytes(request).await?;
    if result.path != mapped_path {
        return Err(
            WorkdirError::Transport("binary read returned a mismatched path".into())
                .with_failure_reason(crate::WorkdirFailureReason::OperationResultMismatch),
        );
    }
    result.path = caller_path;
    Ok(result)
}

#[async_trait]
impl WorkdirSession for ScopedWorkdirSession {
    fn attachment_connection_id(&self) -> Option<&str> {
        self.source.attachment_connection_id()
    }

    fn workdir(&self) -> &Workdir {
        self.source.workdir()
    }

    fn capabilities(&self) -> WorkdirSessionCapabilities {
        self.capabilities
    }

    fn environment(&self) -> crate::WorkdirSessionEnvironment {
        let mut environment = self.source.environment();
        let source_cwd = environment.cwd.clone();
        environment.cwd = FsPath::new(
            Path::new(source_cwd.as_str())
                .join(self.cwd.as_str())
                .to_str()
                .expect("validated UTF-8 paths"),
        )
        .expect("validated session cwd");
        if let Some(scope) = &self.scope {
            if let Some(inherited) = environment.scope.take() {
                environment
                    .restrictions
                    .push(format!("Provider allow ceiling: {inherited:?}"));
            }
            environment.scope = Some(
                scope
                    .iter()
                    .cloned()
                    .map(|mut rule| {
                        rule.target = FsPath::new(
                            Path::new(source_cwd.as_str())
                                .join(rule.target.as_str())
                                .to_str()
                                .expect("validated UTF-8 paths"),
                        )
                        .expect("validated scope target");
                        rule
                    })
                    .collect(),
            );
        }
        environment.capabilities = self.capabilities();
        environment
    }

    async fn authorize_scope_path(
        &self,
        mut request: WorkdirScopeAuthorizationRequest,
    ) -> Result<(), WorkdirError> {
        let _scope_guard = self.scope_lock.lock().await;
        // Like filesystem operations, requests use this session's coordinates.
        // Keep every wrapper's attenuation before asking the provider to resolve
        // symlinks; forwarding the caller's rules alone would discard our scope.
        for rule in &mut request.rules {
            rule.target = self.resolve_path(&rule.target)?;
        }
        self.validate_scope(&request.rules, false)?;
        request.path = self
            .resolve_operation_path(&request.path, request.permission)
            .await?;
        match request.permission {
            WorkdirToolScopePermission::Read => {
                self.ensure_read(&request.path, WorkdirSessionCapability::Read)?;
            }
            WorkdirToolScopePermission::Write => {
                self.ensure_write(&request.path, WorkdirSessionCapability::Write)?;
            }
        }
        self.source.authorize_scope_path(request).await?;
        self.ensure_active()
    }

    async fn scope_rules_overlap(
        &self,
        mut request: WorkdirScopeOverlapRequest,
    ) -> Result<bool, WorkdirError> {
        let _scope_guard = self.scope_lock.lock().await;
        // Comparing write rules is a read-only query, not a write authorization.
        // In particular it must work while those paths are leased to children.
        for rule in [&mut request.left, &mut request.right] {
            rule.target = self
                .resolve_operation_path(&rule.target, WorkdirToolScopePermission::Read)
                .await?;
            self.ensure_read(&rule.target, WorkdirSessionCapability::Read)?;
        }
        let overlaps = self.source.scope_rules_overlap(request).await?;
        self.ensure_active()?;
        Ok(overlaps)
    }

    async fn checkout_search(
        &self,
        mut request: crate::CheckoutSearchRequest,
    ) -> Result<crate::CheckoutSearchResult, WorkdirError> {
        let _scope_guard = self.scope_lock.lock().await;
        request.validate()?;
        let path = self
            .resolve_operation_path(request.operation.path(), WorkdirToolScopePermission::Read)
            .await?;
        self.ensure_read(&path, request.operation.capability())?;
        *request.operation.path_mut() = path;
        // List cursors stay output_root-relative, just like source results.
        // Composing output_root below handles their coordinates without stat
        // of a key that may have disappeared between live pages.
        request.output_root = self.resolve_path(&request.output_root)?;
        for layer in &mut request.scope_layers {
            for rule in layer {
                rule.target = self.resolve_path(&rule.target)?;
            }
        }
        if let Some(rules) = &self.scope {
            request.scope_layers.push(rules.clone());
        }
        request.validate()?;
        // Source results already use the composed output_root, not this source's
        // cwd. Rewriting them here would duplicate cwd through nested wrappers.
        let result = self.source.checkout_search(request).await?;
        self.ensure_active()?;
        Ok(result)
    }

    async fn checkout_observe(
        &self,
        caller_path: crate::WorkdirPath,
    ) -> Result<crate::CheckoutObservation, WorkdirError> {
        let _scope_guard = self.scope_lock.lock().await;
        let path = self
            .resolve_operation_path(&caller_path, WorkdirToolScopePermission::Read)
            .await?;
        self.ensure_read(&path, WorkdirSessionCapability::Read)?;
        let mut observation = self.source.checkout_observe(path.clone()).await?;
        observation.capabilities = observation.capabilities.intersection(self.capabilities());
        // Capability bits must not advertise authority over a read-only path or
        // a path whose write authority is currently leased to a child.
        if self
            .resolve_operation_path(&caller_path, WorkdirToolScopePermission::Write)
            .await
            .is_err()
            || self
                .ensure_write(&path, WorkdirSessionCapability::Write)
                .is_err()
        {
            observation.capabilities = observation
                .capabilities
                .intersection(WorkdirSessionCapabilities::READ_ONLY);
        }
        observation.path = caller_path;
        Ok(observation)
    }
    async fn checkout_execute(
        &self,
        mut request: crate::CheckoutRequest,
    ) -> Result<crate::CheckoutResult, WorkdirError> {
        let _scope_guard = self.scope_lock.lock().await;
        let caller_path = request.target.clone();
        let capability = request.operation.capability();
        let permission = if capability == WorkdirSessionCapability::Read {
            WorkdirToolScopePermission::Read
        } else {
            WorkdirToolScopePermission::Write
        };
        let path = self
            .resolve_operation_path(&request.target, permission)
            .await?;
        if permission == WorkdirToolScopePermission::Read {
            self.ensure_read(&path, capability)?;
        } else {
            self.ensure_write(&path, capability)?;
        }
        let result_path = caller_path;
        if let crate::CheckoutOperation::Create {
            path: destination, ..
        } = &mut request.operation
        {
            let suffix = crate::checkout::create_relative_path(&request.target, destination)?;
            let mut intermediate = std::path::PathBuf::from(request.target.as_str());
            let mut components = suffix.components().peekable();
            while let Some(component) = components.next() {
                intermediate.push(component.as_os_str());
                if components.peek().is_some() {
                    let intermediate =
                        crate::WorkdirPath::new(intermediate.to_str().ok_or_else(|| {
                            WorkdirError::InvalidPath("non-UTF8 Create path".into())
                        })?)?;
                    let resolved = self
                        .resolve_operation_path(&intermediate, WorkdirToolScopePermission::Write)
                        .await?;
                    self.ensure_write(&resolved, WorkdirSessionCapability::Write)?;
                }
            }
            let resolved = self
                .resolve_operation_path(destination, WorkdirToolScopePermission::Write)
                .await?;
            self.ensure_write(&resolved, WorkdirSessionCapability::Write)?;
            *destination = resolved;
        }
        request.target = path;
        let mut result = self.source.checkout_execute(request).await?;
        result.observation.path = result_path.clone();
        result.observation.capabilities = result
            .observation
            .capabilities
            .intersection(self.capabilities());
        if self
            .resolve_operation_path(&result_path, WorkdirToolScopePermission::Write)
            .await
            .is_err()
            || self
                .ensure_write(
                    &self.resolve_path(&result_path)?,
                    WorkdirSessionCapability::Write,
                )
                .is_err()
        {
            result.observation.capabilities = result
                .observation
                .capabilities
                .intersection(WorkdirSessionCapabilities::READ_ONLY);
        }
        if let crate::CheckoutOutput::Read(read) = &mut result.output {
            read.path = result_path.clone();
        }
        if let crate::CheckoutOutput::ReadBytes(read) = &mut result.output {
            read.path = result_path;
        }
        Ok(result)
    }

    async fn filesystem_capacity(
        &self,
        request: crate::FilesystemCapacityRequest,
    ) -> Result<crate::FilesystemCapacityResult, WorkdirError> {
        self.checked_filesystem_capacity(crate::CheckedFilesystemCapacityRequest::new(request))
            .await
    }

    async fn checked_filesystem_capacity(
        &self,
        mut request: crate::CheckedFilesystemCapacityRequest,
    ) -> Result<crate::FilesystemCapacityResult, WorkdirError> {
        let _scope_guard = self.scope_lock.lock().await;
        request.validate()?;
        let caller_path = request.request.path.clone();
        request.request.path = self
            .resolve_operation_path(&caller_path, WorkdirToolScopePermission::Read)
            .await?;
        self.ensure_read(&request.request.path, WorkdirSessionCapability::Read)?;
        for layer in &mut request.scope_layers {
            for rule in layer {
                rule.target = self.resolve_path(&rule.target)?;
            }
        }
        if let Some(rules) = &self.scope {
            request.scope_layers.push(rules.clone());
        }
        request.validate()?;
        let mut result = self.source.checked_filesystem_capacity(request).await?;
        self.ensure_active()?;
        result.path = caller_path;
        Ok(result)
    }

    async fn stat(&self, mut request: StatRequest) -> Result<StatResult, WorkdirError> {
        let path = self
            .resolve_operation_path(&request.path, WorkdirToolScopePermission::Read)
            .await?;
        self.ensure_read(&path, WorkdirSessionCapability::Read)?;
        let caller_path = request.path.clone();
        request.path = path;
        let mut result = self.source.stat(request).await?;
        result.path = caller_path;
        Ok(result)
    }

    async fn read(&self, mut request: ReadRequest) -> Result<ReadResult, WorkdirError> {
        let path = self
            .resolve_operation_path(&request.path, WorkdirToolScopePermission::Read)
            .await?;
        self.ensure_read(&path, WorkdirSessionCapability::Read)?;
        let caller_path = request.path.clone();
        request.path = path;
        let mut result = self.source.read(request).await?;
        result.path = caller_path;
        Ok(result)
    }

    async fn read_bytes(&self, request: ReadBytesRequest) -> Result<ReadBytesResult, WorkdirError> {
        let path = self
            .resolve_operation_path(&request.path, WorkdirToolScopePermission::Read)
            .await?;
        self.ensure_read(&path, WorkdirSessionCapability::Read)?;
        read_bytes_at_mapped_path(self.source.as_ref(), request, path).await
    }

    async fn write(&self, mut request: WriteRequest) -> Result<WriteResult, WorkdirError> {
        let _scope_guard = self.scope_lock.lock().await;
        let path = self
            .resolve_operation_path(&request.path, WorkdirToolScopePermission::Write)
            .await?;
        self.ensure_write(&path, WorkdirSessionCapability::Write)?;
        request.path = path;
        self.source.write(request).await
    }

    async fn edit(&self, mut request: EditRequest) -> Result<EditResult, WorkdirError> {
        let _scope_guard = self.scope_lock.lock().await;
        let path = self
            .resolve_operation_path(&request.path, WorkdirToolScopePermission::Write)
            .await?;
        self.ensure_write(&path, WorkdirSessionCapability::Edit)?;
        request.path = path;
        self.source.edit(request).await
    }

    async fn list(&self, mut request: ListRequest) -> Result<ListResult, WorkdirError> {
        if self.scope.is_some() || !self.cwd.is_root() {
            return match self
                .checkout_search(crate::CheckoutSearchRequest::new(
                    crate::CheckoutSearchOperation::List(request),
                ))
                .await?
            {
                crate::CheckoutSearchResult::List(result) => Ok(result),
                _ => Err(WorkdirError::Unavailable(
                    "mismatched checkout search result".into(),
                )),
            };
        }
        let path = self
            .resolve_operation_path(&request.path, WorkdirToolScopePermission::Read)
            .await?;
        self.ensure_read(&path, WorkdirSessionCapability::Read)?;
        request.path = path;
        self.source.list(request).await
    }

    async fn glob(&self, mut request: GlobRequest) -> Result<GlobResult, WorkdirError> {
        if self.scope.is_some() || !self.cwd.is_root() {
            return match self
                .checkout_search(crate::CheckoutSearchRequest::new(
                    crate::CheckoutSearchOperation::Glob(request),
                ))
                .await?
            {
                crate::CheckoutSearchResult::Glob(result) => Ok(result),
                _ => Err(WorkdirError::Unavailable(
                    "mismatched checkout search result".into(),
                )),
            };
        }
        let path = self
            .resolve_operation_path(&request.path, WorkdirToolScopePermission::Read)
            .await?;
        self.ensure_read(&path, WorkdirSessionCapability::Glob)?;
        request.path = path;
        self.source.glob(request).await
    }

    async fn grep(&self, mut request: GrepRequest) -> Result<GrepResult, WorkdirError> {
        if self.scope.is_some() || !self.cwd.is_root() {
            return match self
                .checkout_search(crate::CheckoutSearchRequest::new(
                    crate::CheckoutSearchOperation::Grep(request),
                ))
                .await?
            {
                crate::CheckoutSearchResult::Grep(result) => Ok(result),
                _ => Err(WorkdirError::Unavailable(
                    "mismatched checkout search result".into(),
                )),
            };
        }
        let path = self
            .resolve_operation_path(&request.path, WorkdirToolScopePermission::Read)
            .await?;
        self.ensure_read(&path, WorkdirSessionCapability::Grep)?;
        request.path = path;
        self.source.grep(request).await
    }

    async fn start_command(&self, request: CommandRequest) -> Result<CommandHandle, WorkdirError> {
        let owner = self.self_ref.upgrade().ok_or(WorkdirError::SessionClosed)?;
        // Retain the session and admission guard through registration even if
        // the transport/caller drops its start future after provider acceptance.
        tokio::spawn(crate::diagnostic::inherit(async move {
            owner.start_command_owned(request).await
        }))
        .await
        .map_err(|error| WorkdirError::Unavailable(format!("command start task failed: {error}")))?
    }

    async fn command_status(&self, handle: CommandHandle) -> Result<CommandStatus, WorkdirError> {
        self.ensure_owned_command(&handle)?;
        self.source.command_status(handle).await
    }

    async fn command_output(
        &self,
        request: CommandOutputRequest,
    ) -> Result<CommandOutput, WorkdirError> {
        self.ensure_owned_command(&request.handle)?;
        let command_id = request.handle.0.clone();
        let read_cursor = self
            .command_reads
            .lock()
            .expect("command cursor mutex poisoned")
            .get(&command_id)
            .cloned();
        let mut read_cursor = match &read_cursor {
            Some(cursor) => Some(cursor.lock().await),
            None => None,
        };
        self.ensure_owned_command(&request.handle)?;
        let output = self.source.command_output(request).await?;
        if let Some(cursor) = &mut read_cursor {
            **cursor = output.next_cursor;
        }
        if let Some(terminal) = &output.terminal {
            self.publish_terminal_if_missing(
                &command_id,
                terminal.status,
                terminal.exit_code,
                output.next_cursor,
                "",
            );
            self.owned_commands
                .lock()
                .expect("scoped command set mutex poisoned")
                .remove(&command_id);
        }
        Ok(output)
    }

    async fn cancel_command(&self, handle: CommandHandle) -> Result<(), WorkdirError> {
        self.ensure_owned_command(&handle)?;
        self.source.cancel_command(handle).await
    }

    fn subscribe_command_events(&self) -> Option<broadcast::Receiver<CommandEvent>> {
        if !self
            .capabilities
            .supports(WorkdirSessionCapability::Command)
        {
            return None;
        }
        Some(self.command_events.subscribe())
    }

    fn command_snapshot(&self) -> Vec<CommandSnapshot> {
        if !self
            .capabilities
            .supports(WorkdirSessionCapability::Command)
        {
            return Vec::new();
        }
        let owned = self
            .owned_commands
            .lock()
            .expect("scoped command set mutex poisoned");
        self.source
            .command_snapshot()
            .into_iter()
            .filter(|snapshot| owned.contains(&snapshot.command_id))
            .collect()
    }

    async fn close(&self) -> Result<(), WorkdirError> {
        self.validity.active.store(false, Ordering::Release);
        if self.closes_source {
            self.source.close().await
        } else {
            Ok(())
        }
    }
}

/// A fail-closed read-only view over an already scoped scoped tool route.
#[derive(Debug)]
pub struct ReadOnlyWorkdirSession {
    inner: WorkdirSessionHandle,
}

impl ReadOnlyWorkdirSession {
    pub fn new(inner: WorkdirSessionHandle) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl WorkdirSession for ReadOnlyWorkdirSession {
    fn attachment_connection_id(&self) -> Option<&str> {
        self.inner.attachment_connection_id()
    }

    fn workdir(&self) -> &Workdir {
        self.inner.workdir()
    }

    fn capabilities(&self) -> WorkdirSessionCapabilities {
        self.inner
            .capabilities()
            .intersection(WorkdirSessionCapabilities::READ_ONLY)
    }

    fn environment(&self) -> crate::WorkdirSessionEnvironment {
        let mut environment = self.inner.environment();
        environment.capabilities = self.capabilities();
        if let Some(scope) = &mut environment.scope {
            for rule in scope {
                rule.permission = WorkdirToolScopePermission::Read;
            }
        }
        environment
    }

    async fn authorize_scope_path(
        &self,
        request: WorkdirScopeAuthorizationRequest,
    ) -> Result<(), WorkdirError> {
        if request.permission == WorkdirToolScopePermission::Write {
            return Err(WorkdirError::denied(
                crate::WorkdirDenialReason::ReadOnlySession,
                "read-only workdir session",
            ));
        }
        self.inner.authorize_scope_path(request).await
    }

    async fn scope_rules_overlap(
        &self,
        request: WorkdirScopeOverlapRequest,
    ) -> Result<bool, WorkdirError> {
        self.inner.scope_rules_overlap(request).await
    }

    async fn checkout_search(
        &self,
        request: crate::CheckoutSearchRequest,
    ) -> Result<crate::CheckoutSearchResult, WorkdirError> {
        if !self
            .capabilities()
            .intersection(self.inner.capabilities())
            .supports(request.operation.capability())
        {
            return Err(WorkdirError::Unsupported(request.operation.capability()));
        }
        self.inner.checkout_search(request).await
    }

    async fn checkout_observe(
        &self,
        path: crate::WorkdirPath,
    ) -> Result<crate::CheckoutObservation, WorkdirError> {
        let mut observation = self.inner.checkout_observe(path).await?;
        observation.capabilities = observation
            .capabilities
            .intersection(WorkdirSessionCapabilities::READ_ONLY);
        Ok(observation)
    }
    async fn checkout_execute(
        &self,
        request: crate::CheckoutRequest,
    ) -> Result<crate::CheckoutResult, WorkdirError> {
        if request.operation.capability() != WorkdirSessionCapability::Read {
            return Err(WorkdirError::Unsupported(request.operation.capability()));
        }
        let mut result = self.inner.checkout_execute(request).await?;
        result.observation.capabilities = result
            .observation
            .capabilities
            .intersection(WorkdirSessionCapabilities::READ_ONLY);
        Ok(result)
    }
    async fn filesystem_capacity(
        &self,
        request: crate::FilesystemCapacityRequest,
    ) -> Result<crate::FilesystemCapacityResult, WorkdirError> {
        self.inner.filesystem_capacity(request).await
    }

    async fn checked_filesystem_capacity(
        &self,
        request: crate::CheckedFilesystemCapacityRequest,
    ) -> Result<crate::FilesystemCapacityResult, WorkdirError> {
        self.inner.checked_filesystem_capacity(request).await
    }

    async fn stat(&self, request: StatRequest) -> Result<StatResult, WorkdirError> {
        self.inner.stat(request).await
    }

    async fn read(&self, request: ReadRequest) -> Result<ReadResult, WorkdirError> {
        self.inner.read(request).await
    }

    async fn read_bytes(&self, request: ReadBytesRequest) -> Result<ReadBytesResult, WorkdirError> {
        self.inner.read_bytes(request).await
    }

    async fn write(&self, _request: WriteRequest) -> Result<WriteResult, WorkdirError> {
        Err(WorkdirError::denied(
            crate::WorkdirDenialReason::ReadOnlySession,
            "read-only workdir session",
        ))
    }

    async fn edit(&self, _request: EditRequest) -> Result<EditResult, WorkdirError> {
        Err(WorkdirError::denied(
            crate::WorkdirDenialReason::ReadOnlySession,
            "read-only workdir session",
        ))
    }

    async fn list(&self, request: ListRequest) -> Result<ListResult, WorkdirError> {
        self.inner.list(request).await
    }

    async fn glob(&self, request: GlobRequest) -> Result<GlobResult, WorkdirError> {
        self.inner.glob(request).await
    }

    async fn grep(&self, request: GrepRequest) -> Result<GrepResult, WorkdirError> {
        self.inner.grep(request).await
    }

    async fn start_command(&self, _request: CommandRequest) -> Result<CommandHandle, WorkdirError> {
        Err(WorkdirError::denied(
            crate::WorkdirDenialReason::ReadOnlySession,
            "read-only workdir session",
        ))
    }

    async fn command_status(&self, _handle: CommandHandle) -> Result<CommandStatus, WorkdirError> {
        Err(WorkdirError::denied(
            crate::WorkdirDenialReason::ReadOnlySession,
            "read-only workdir session",
        ))
    }

    async fn command_output(
        &self,
        _request: CommandOutputRequest,
    ) -> Result<CommandOutput, WorkdirError> {
        Err(WorkdirError::denied(
            crate::WorkdirDenialReason::ReadOnlySession,
            "read-only workdir session",
        ))
    }

    async fn cancel_command(&self, _handle: CommandHandle) -> Result<(), WorkdirError> {
        Err(WorkdirError::denied(
            crate::WorkdirDenialReason::ReadOnlySession,
            "read-only workdir session",
        ))
    }

    async fn close(&self) -> Result<(), WorkdirError> {
        self.inner.close().await
    }
}

fn forward_owned_command_events(
    receiver: Option<broadcast::Receiver<CommandEvent>>,
    owned_commands: Arc<Mutex<HashSet<String>>>,
    pending_command_events: Arc<Mutex<HashMap<String, Vec<CommandEvent>>>>,
    starting_tool_calls: Arc<Mutex<HashSet<String>>>,
    forwarded_starts: Arc<Mutex<HashSet<String>>>,
    forwarded_terminals: Arc<Mutex<HashSet<String>>>,
    sender: broadcast::Sender<CommandEvent>,
) -> Option<tokio::task::JoinHandle<()>> {
    let mut receiver = receiver?;
    Some(tokio::spawn(async move {
        loop {
            let event = match receiver.recv().await {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            };
            let command_id = command_event_id(&event).to_string();
            let mut owned = owned_commands
                .lock()
                .expect("scoped command set mutex poisoned");
            if !owned.contains(&command_id) {
                let claimed = matches!(
                    &event,
                    CommandEvent::Started {
                        tool_call_id: Some(tool_call_id),
                        ..
                    } if starting_tool_calls
                        .lock()
                        .expect("starting tool call mutex poisoned")
                        .contains(tool_call_id)
                );
                if !claimed {
                    continue;
                }
                owned.insert(command_id.clone());
                pending_command_events
                    .lock()
                    .expect("pending scoped command event mutex poisoned")
                    .entry(command_id)
                    .or_default()
                    .push(event);
                continue;
            }
            let mut pending = pending_command_events
                .lock()
                .expect("pending scoped command event mutex poisoned");
            if let Some(events) = pending.get_mut(&command_id) {
                if events.len() < 64 {
                    events.push(event);
                }
                continue;
            }
            drop(pending);
            drop(owned);
            publish_owned_command_event(&sender, &forwarded_starts, &forwarded_terminals, event);
        }
    }))
}

fn command_event_id(event: &CommandEvent) -> &str {
    match event {
        CommandEvent::Started { command_id, .. }
        | CommandEvent::Output { command_id, .. }
        | CommandEvent::Terminal { command_id, .. } => command_id,
    }
}

fn publish_owned_command_event(
    sender: &broadcast::Sender<CommandEvent>,
    forwarded_starts: &Mutex<HashSet<String>>,
    forwarded_terminals: &Mutex<HashSet<String>>,
    event: CommandEvent,
) {
    let command_id = command_event_id(&event);
    let mut terminals = forwarded_terminals
        .lock()
        .expect("forwarded terminal command mutex poisoned");
    match &event {
        CommandEvent::Terminal { .. } if !terminals.insert(command_id.to_string()) => return,
        CommandEvent::Started { .. } if terminals.contains(command_id) => return,
        CommandEvent::Started { .. }
            if !forwarded_starts
                .lock()
                .expect("forwarded command start mutex poisoned")
                .insert(command_id.to_string()) =>
        {
            return;
        }
        CommandEvent::Output { .. } if terminals.contains(command_id) => return,
        _ => {}
    }
    drop(terminals);
    let _ = sender.send(event);
}

fn unix_timestamp_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

pub(crate) fn rule_allows_path(
    rule: &WorkdirToolScopeRule,
    path: &FsPath,
    required: WorkdirToolScopePermission,
) -> bool {
    if required == WorkdirToolScopePermission::Write
        && rule.permission != WorkdirToolScopePermission::Write
    {
        return false;
    }
    path_in_rule(rule, path)
}

fn path_in_rule(rule: &WorkdirToolScopeRule, path: &FsPath) -> bool {
    let target = Path::new(rule.target.as_str());
    let path = Path::new(path.as_str());
    if path == target {
        return true;
    }
    let Ok(suffix) = path.strip_prefix(target) else {
        return false;
    };
    let depth = suffix.components().count();
    rule.recursive || depth <= 1
}

fn rule_contains_rule(parent: &WorkdirToolScopeRule, child: &WorkdirToolScopeRule) -> bool {
    if child.permission == WorkdirToolScopePermission::Write
        && parent.permission != WorkdirToolScopePermission::Write
    {
        return false;
    }
    // Resolved < Logical: a child may narrow a Logical grant to Resolved,
    // but cannot turn a Resolved parent grant into logical-alias authority.
    if parent.symlink_policy < child.symlink_policy {
        return false;
    }
    if !path_in_rule(parent, &child.target) {
        return false;
    }
    if parent.recursive {
        return true;
    }
    !child.recursive && parent.target == child.target
}

#[cfg(test)]
mod tests {
    use std::fs;

    use manifest::{Permission, Scope, ScopeConfig, ScopeRule, SharedScope};
    use tempfile::TempDir;

    use super::*;
    use crate::LocalWorkdirSession;

    include!("scope_delegation_tests.rs");

    fn fs_path(path: &str) -> FsPath {
        FsPath::new(path).unwrap()
    }

    fn session(root: &Path) -> WorkdirToolBroker {
        let scope = SharedScope::new(
            Scope::from_config(&ScopeConfig {
                allow: vec![ScopeRule {
                    target: root.to_path_buf(),
                    permission: Permission::Write,
                    recursive: true,
                    symlink_policy: Default::default(),
                }],
                deny: Vec::new(),
            })
            .unwrap(),
        );
        WorkdirToolBroker::new(Arc::new(
            LocalWorkdirSession::materialized_bound(
                Workdir::new("delegation-test"),
                root.to_path_buf(),
                root.to_path_buf(),
                scope,
                WorkdirSessionCapabilities::ALL,
            )
            .with_command_host(crate::CommandHost::unconfined())
            .unwrap(),
        ))
    }

    #[derive(Debug)]
    struct BlockingWriteSession {
        inner: Arc<LocalWorkdirSession>,
        entered: tokio::sync::watch::Sender<bool>,
        release: Arc<tokio::sync::Notify>,
        block_next_write: std::sync::atomic::AtomicBool,
        fail_command_recovery: AtomicBool,
        unknown_start_requests: Mutex<Vec<CommandRequest>>,
    }

    #[async_trait]
    impl WorkdirSession for BlockingWriteSession {
        fn workdir(&self) -> &Workdir {
            self.inner.workdir()
        }

        fn capabilities(&self) -> WorkdirSessionCapabilities {
            self.inner.capabilities()
        }

        async fn authorize_scope_path(
            &self,
            request: WorkdirScopeAuthorizationRequest,
        ) -> Result<(), WorkdirError> {
            self.inner.authorize_scope_path(request).await
        }

        async fn scope_rules_overlap(
            &self,
            request: WorkdirScopeOverlapRequest,
        ) -> Result<bool, WorkdirError> {
            self.inner.scope_rules_overlap(request).await
        }

        async fn stat(&self, request: StatRequest) -> Result<StatResult, WorkdirError> {
            self.inner.stat(request).await
        }

        async fn read(&self, request: ReadRequest) -> Result<ReadResult, WorkdirError> {
            self.inner.read(request).await
        }

        async fn write(&self, request: WriteRequest) -> Result<WriteResult, WorkdirError> {
            if self.block_next_write.swap(false, Ordering::AcqRel) {
                let _ = self.entered.send(true);
                self.release.notified().await;
            }
            WorkdirSession::write(self.inner.as_ref(), request).await
        }

        async fn edit(&self, request: EditRequest) -> Result<EditResult, WorkdirError> {
            self.inner.edit(request).await
        }

        async fn list(&self, request: ListRequest) -> Result<ListResult, WorkdirError> {
            self.inner.list(request).await
        }

        async fn glob(&self, request: GlobRequest) -> Result<GlobResult, WorkdirError> {
            self.inner.glob(request).await
        }

        async fn grep(&self, request: GrepRequest) -> Result<GrepResult, WorkdirError> {
            self.inner.grep(request).await
        }

        async fn start_command(
            &self,
            request: CommandRequest,
        ) -> Result<CommandHandle, WorkdirError> {
            if request.command == "sleep 30; : unknown-start" {
                let first = {
                    let mut requests = self.unknown_start_requests.lock().unwrap();
                    let first = requests.is_empty();
                    requests.push(request.clone());
                    first
                };
                if self.fail_command_recovery.load(Ordering::Acquire) {
                    if first {
                        self.inner.start_command(request).await?;
                        return Err(WorkdirError::OutcomeUnknown(
                            "accepted response lost".into(),
                        ));
                    }
                    return Err(WorkdirError::Denied(crate::WorkdirDenial {
                        reason: None,
                        message: "recovery denied after prior unknown acceptance".into(),
                    }));
                }
            }
            self.inner.start_command(request).await
        }

        async fn command_status(
            &self,
            handle: CommandHandle,
        ) -> Result<CommandStatus, WorkdirError> {
            self.inner.command_status(handle).await
        }

        async fn command_output(
            &self,
            request: CommandOutputRequest,
        ) -> Result<CommandOutput, WorkdirError> {
            self.inner.command_output(request).await
        }

        async fn cancel_command(&self, handle: CommandHandle) -> Result<(), WorkdirError> {
            self.inner.cancel_command(handle).await
        }

        fn subscribe_command_events(&self) -> Option<broadcast::Receiver<CommandEvent>> {
            self.inner.subscribe_command_events()
        }

        fn command_snapshot(&self) -> Vec<CommandSnapshot> {
            self.inner.command_snapshot()
        }

        async fn close(&self) -> Result<(), WorkdirError> {
            self.inner.close().await
        }
    }

    fn blocking_session(
        root: &Path,
    ) -> (
        WorkdirToolBroker,
        tokio::sync::watch::Receiver<bool>,
        Arc<tokio::sync::Notify>,
    ) {
        let scope = SharedScope::new(Scope::writable(root).unwrap());
        let inner = Arc::new(
            LocalWorkdirSession::materialized_bound(
                Workdir::new("blocking-delegation-test"),
                root.to_path_buf(),
                root.to_path_buf(),
                scope,
                WorkdirSessionCapabilities::ALL,
            )
            .with_command_host(crate::CommandHost::unconfined())
            .unwrap(),
        );
        let (entered, receiver) = tokio::sync::watch::channel(false);
        let release = Arc::new(tokio::sync::Notify::new());
        let source = Arc::new(BlockingWriteSession {
            inner,
            entered,
            release: release.clone(),
            block_next_write: std::sync::atomic::AtomicBool::new(true),
            fail_command_recovery: AtomicBool::new(false),
            unknown_start_requests: Mutex::new(Vec::new()),
        });
        (WorkdirToolBroker::new(source), receiver, release)
    }

    #[tokio::test]
    async fn checkout_search_unsupported_source_never_falls_back_to_broad_traversal() {
        let root = TempDir::new().unwrap();
        fs::create_dir(root.path().join("child")).unwrap();
        fs::write(root.path().join("child/a"), "needle").unwrap();
        let (parent, _, _) = blocking_session(root.path());
        // Unscoped normal Tools still use their established provider contract.
        assert_eq!(
            parent
                .list(ListRequest {
                    after: None,
                    path: fs_path("child"),
                    limit: 100
                })
                .await
                .unwrap()
                .entries
                .len(),
            1
        );
        let child = parent
            .scope(request("child", WorkdirToolScopePermission::Read))
            .await
            .unwrap();
        assert!(matches!(
            child
                .tool_session()
                .list(ListRequest {
                    after: None,
                    path: FsPath::root(),
                    limit: 100
                })
                .await,
            Err(WorkdirError::UnsupportedOperation(_))
        ));
        assert!(matches!(
            child
                .tool_session()
                .checkout_search(crate::CheckoutSearchRequest::new(
                    crate::CheckoutSearchOperation::List(ListRequest {
                        after: None,
                        path: FsPath::root(),
                        limit: 100
                    })
                ))
                .await,
            Err(WorkdirError::UnsupportedOperation(_))
        ));
    }

    fn request(path: &str, permission: WorkdirToolScopePermission) -> WorkdirToolScope {
        WorkdirToolScope {
            rules: vec![WorkdirToolScopeRule {
                target: fs_path(path),
                permission,
                recursive: true,
                symlink_policy: Default::default(),
            }],
            cwd: fs_path(path),
            command: permission == WorkdirToolScopePermission::Write,
        }
    }

    #[tokio::test]
    async fn start_ids_are_scope_private_and_replay_preserves_ownership() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("one")).unwrap();
        fs::create_dir_all(root.path().join("two")).unwrap();
        let parent = session(root.path());
        let one = parent
            .scope(request("one", WorkdirToolScopePermission::Write))
            .await
            .unwrap();
        let two = parent
            .scope(request("two", WorkdirToolScopePermission::Write))
            .await
            .unwrap();
        let command = CommandRequest {
            start_id: uuid::Uuid::now_v7().to_string(),
            command: "sleep 30".into(),
            timeout_secs: 60,
            transport_byte_budget: 100,
            cwd: FsPath::root(),
            tool_call_id: None,
        };
        let first = one.start_command(command.clone()).await.unwrap();
        assert_eq!(one.start_command(command.clone()).await.unwrap(), first);
        assert!(two.command_status(first.clone()).await.is_err());
        assert!(two.cancel_command(first.clone()).await.is_err());
        assert!(
            two.command_output(CommandOutputRequest {
                handle: first.clone(),
                cursor: 0,
                limit: 100,
                wait: false
            })
            .await
            .is_err()
        );
        let second = two.start_command(command.clone()).await.unwrap();
        assert_ne!(first, second);
        assert_eq!(one.start_command(command.clone()).await.unwrap(), first);
        let mut changed = command;
        changed.transport_byte_budget += 1;
        assert!(matches!(
            one.start_command(changed).await,
            Err(WorkdirError::Conflict(_))
        ));
        one.close().await.unwrap();
        assert!(two.command_status(second).await.is_ok());
        two.close().await.unwrap();
    }

    fn read(path: &str) -> ReadRequest {
        ReadRequest {
            path: fs_path(path),
            offset: 0,
            limit: 20,
            max_bytes: 1024,
        }
    }

    fn read_bytes(path: &str) -> ReadBytesRequest {
        ReadBytesRequest {
            path: fs_path(path),
            offset: 0,
            max_bytes: 1024,
            expected_hash: None,
        }
    }

    fn write(path: &str, content: &str) -> WriteRequest {
        WriteRequest {
            path: fs_path(path),
            content: content.as_bytes().to_vec(),
            expected_hash: None,
        }
    }

    async fn run_command(
        session: &WorkdirSessionHandle,
        command: impl Into<String>,
        tool_call_id: impl Into<String>,
    ) -> crate::command_test_support::CollectedCommand {
        let handle = session
            .start_command(CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                command: command.into(),
                timeout_secs: 5,

                cwd: FsPath::root(),

                tool_call_id: Some(tool_call_id.into()),
            })
            .await
            .unwrap();
        session
            .collect_command_output(CommandOutputRequest {
                handle,
                cursor: 0,
                limit: 1024,
                wait: true,
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn workdir_tool_broker_session_forwards_command_telemetry() {
        let root = TempDir::new().unwrap();
        let parent = session(root.path());
        let mut events = parent
            .subscribe_command_events()
            .expect("delegation wrapper must preserve command observation");
        let handle = parent
            .start_command(CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                command: "printf ready; sleep 0.2; printf done".into(),
                timeout_secs: 5,

                cwd: FsPath::root(),

                tool_call_id: Some("tool-delegated".into()),
            })
            .await
            .unwrap();

        let first_output = loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
                .await
                .expect("delegated command telemetry should not stall")
                .unwrap();
            if let CommandEvent::Output { content, .. } = event {
                break content;
            }
        };
        assert_eq!(first_output, "ready");
        let snapshots = parent.command_snapshot();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].command_id, handle.0);
        assert_eq!(snapshots[0].status, CommandStatus::Running);
        assert_eq!(snapshots[0].stdout.content, "ready");

        let output = parent
            .collect_command_output(CommandOutputRequest {
                handle,
                cursor: 0,
                limit: 1024,
                wait: true,
            })
            .await
            .unwrap();
        assert_eq!(output.status, CommandStatus::Completed);
        assert_eq!(output.content, "readydone");
        assert!(parent.command_snapshot().is_empty());
    }

    #[tokio::test]
    async fn write_scope_without_command_grant_has_no_command_capability() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("work")).unwrap();
        let parent = session(root.path());
        let child = parent
            .scope(WorkdirToolScope {
                rules: vec![WorkdirToolScopeRule {
                    target: fs_path("work"),
                    permission: WorkdirToolScopePermission::Write,
                    recursive: true,
                    symlink_policy: Default::default(),
                }],
                cwd: fs_path("work"),
                command: false,
            })
            .await
            .unwrap();

        assert!(child.capabilities.supports(WorkdirSessionCapability::Write));
        assert!(
            !child
                .capabilities
                .supports(WorkdirSessionCapability::Command)
        );
        let error = child
            .start_command(CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                command: "pwd".into(),
                timeout_secs: 5,

                cwd: FsPath::root(),

                tool_call_id: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(error, WorkdirError::Denied(_)));
    }

    #[tokio::test]
    async fn scoped_commands_use_child_cwd_and_do_not_leak_to_parent_or_siblings() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("one")).unwrap();
        fs::create_dir_all(root.path().join("two")).unwrap();
        let parent = session(root.path());
        let mut parent_events = parent.subscribe_command_events().unwrap();
        let first = parent
            .scope(request("one", WorkdirToolScopePermission::Write))
            .await
            .unwrap();
        let second = parent
            .scope(request("two", WorkdirToolScopePermission::Write))
            .await
            .unwrap();
        let mut first_events = first.subscribe_command_events().unwrap();
        let mut second_events = second.subscribe_command_events().unwrap();

        let handle = first
            .start_command(CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                command: "pwd; sleep 0.2".into(),
                timeout_secs: 5,

                cwd: FsPath::root(),

                tool_call_id: Some("first-command".into()),
            })
            .await
            .unwrap();
        assert!(matches!(
            first_events.recv().await.unwrap(),
            CommandEvent::Started { .. }
        ));
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_millis(50), parent_events.recv()).await,
            Err(_)
        ));
        assert!(parent.command_snapshot().is_empty());
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_millis(50), second_events.recv()).await,
            Err(_)
        ));
        assert!(matches!(
            second.command_status(handle.clone()).await,
            Err(WorkdirError::UnknownCommand(_))
        ));

        let output = first
            .collect_command_output(CommandOutputRequest {
                handle,
                cursor: 0,
                limit: 4096,
                wait: true,
            })
            .await
            .unwrap();
        let expected = root.path().join("one").to_string_lossy().into_owned();
        assert!(
            output
                .content
                .lines()
                .next()
                .is_some_and(|line| line == expected)
        );
    }

    #[test]
    fn workdir_rule_defaults_to_resolved_symlink_policy_on_restore() {
        let rule: WorkdirToolScopeRule = serde_json::from_value(serde_json::json!({
            "target": "src",
            "permission": "read",
            "recursive": true
        }))
        .unwrap();
        assert_eq!(rule.symlink_policy, SymlinkPolicy::Resolved);
    }

    #[test]
    fn non_recursive_rule_covers_target_and_direct_children_only() {
        let rule = WorkdirToolScopeRule {
            target: fs_path("docs"),
            permission: WorkdirToolScopePermission::Read,
            recursive: false,
            symlink_policy: Default::default(),
        };
        assert!(path_in_rule(&rule, &fs_path("docs")));
        assert!(path_in_rule(&rule, &fs_path("docs/readme.md")));
        assert!(!path_in_rule(&rule, &fs_path("docs/guides/start.md")));
    }

    #[tokio::test]
    async fn read_only_delegation_allows_prefix_and_denies_mutation() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("docs")).unwrap();
        fs::create_dir_all(root.path().join("secret")).unwrap();
        fs::write(root.path().join("docs/readme.md"), "visible").unwrap();
        fs::write(root.path().join("secret/key"), "hidden").unwrap();
        let parent = session(root.path());

        let child = parent
            .scope(request("docs", WorkdirToolScopePermission::Read))
            .await
            .unwrap();
        assert_eq!(child.capabilities, WorkdirSessionCapabilities::READ_ONLY);
        assert_eq!(
            child.read(read("readme.md")).await.unwrap().bytes,
            b"visible"
        );
        let binary = child.read_bytes(read_bytes("readme.md")).await.unwrap();
        assert_eq!(binary.path, fs_path("readme.md"));
        assert_eq!(binary.bytes, b"visible");
        assert!(matches!(
            child.write(write("new.md", "no")).await,
            Err(WorkdirError::Denied(_))
        ));
        assert!(
            !child
                .capabilities
                .supports(WorkdirSessionCapability::Command)
        );
        assert!(child.subscribe_command_events().is_none());
        assert!(child.command_snapshot().is_empty());
        assert!(matches!(
            child
                .start_command(CommandRequest {
                    start_id: uuid::Uuid::now_v7().to_string(),
                    transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                    command: "printf denied".into(),
                    timeout_secs: 5,

                    cwd: FsPath::root(),

                    tool_call_id: Some("read-only-command".into()),
                })
                .await,
            Err(WorkdirError::Denied(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn provider_scope_rejects_symlink_aliases_by_default() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("granted")).unwrap();
        fs::create_dir_all(root.path().join("secret")).unwrap();
        fs::write(root.path().join("secret/key"), "hidden").unwrap();
        symlink("../secret/key", root.path().join("granted/link")).unwrap();
        let parent = session(root.path());
        let child = parent
            .scope(request("granted", WorkdirToolScopePermission::Read))
            .await
            .unwrap();

        assert!(matches!(
            child.read(read("link")).await,
            Err(WorkdirError::Denied(message))
                if message.message.contains("provider-resolved delegated scope")
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolved_scope_follows_its_target_but_rejects_nested_escape() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("target")).unwrap();
        fs::create_dir_all(root.path().join("secret")).unwrap();
        fs::write(root.path().join("target/visible"), "visible").unwrap();
        fs::write(root.path().join("secret/key"), "hidden").unwrap();
        symlink("target", root.path().join("granted")).unwrap();
        symlink("../secret/key", root.path().join("target/escape")).unwrap();
        let parent = session(root.path());
        let child = parent
            .scope(request("granted", WorkdirToolScopePermission::Read))
            .await
            .unwrap();

        assert_eq!(child.read(read("visible")).await.unwrap().bytes, b"visible");
        assert!(matches!(
            child.read(read("escape")).await,
            Err(WorkdirError::Denied(message))
                if message.message.contains("provider-resolved delegated scope")
        ));
    }

    #[tokio::test]
    async fn write_and_overlapping_scope_admission_are_serialized() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("shared")).unwrap();
        let (parent, mut entered, release) = blocking_session(root.path());
        let writer = {
            let parent = parent.clone();
            tokio::spawn(async move { parent.write(write("shared/file", "written")).await })
        };
        entered.changed().await.unwrap();
        assert!(*entered.borrow());

        let mut admission = {
            let parent = parent.clone();
            tokio::spawn(async move {
                parent
                    .scope(request("shared", WorkdirToolScopePermission::Write))
                    .await
            })
        };
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut admission)
                .await
                .is_err(),
            "scope admission must wait for the in-flight parent write"
        );

        release.notify_waiters();
        writer.await.unwrap().unwrap();
        let lease = tokio::time::timeout(std::time::Duration::from_secs(1), admission)
            .await
            .expect("scope admission should resume after write completion")
            .unwrap()
            .unwrap();
        drop(lease);
    }

    #[tokio::test]
    async fn read_rules_do_not_expand_child_write_lease_conflicts() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("leased")).unwrap();
        fs::create_dir_all(root.path().join("other")).unwrap();
        let parent = session(root.path());
        let child = parent
            .scope(WorkdirToolScope {
                rules: vec![
                    WorkdirToolScopeRule {
                        target: fs_path("leased"),
                        permission: WorkdirToolScopePermission::Write,
                        recursive: true,
                        symlink_policy: SymlinkPolicy::Resolved,
                    },
                    WorkdirToolScopeRule {
                        target: FsPath::root(),
                        permission: WorkdirToolScopePermission::Read,
                        recursive: true,
                        symlink_policy: SymlinkPolicy::Resolved,
                    },
                ],
                cwd: fs_path("leased"),
                command: false,
            })
            .await
            .unwrap();

        parent
            .write(write("other/parent", "allowed"))
            .await
            .unwrap();
        let sibling = parent
            .scope(request("other", WorkdirToolScopePermission::Write))
            .await
            .unwrap();
        sibling.write(write("sibling", "allowed")).await.unwrap();
        drop(child);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sibling_write_scopes_reject_distinct_aliases_to_same_resolved_target() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("target")).unwrap();
        symlink("target", root.path().join("alias-a")).unwrap();
        symlink("target", root.path().join("alias-b")).unwrap();
        let parent = session(root.path());
        let _first = parent
            .scope(request("alias-a", WorkdirToolScopePermission::Write))
            .await
            .unwrap();

        assert!(matches!(
            parent
                .scope(request("alias-b", WorkdirToolScopePermission::Write))
                .await,
            Err(WorkdirError::Denied(message))
                if message.message.contains("overlaps an active child scope after provider resolution")
        ));
        assert!(matches!(
            parent
                .write(WriteRequest {
                    path: FsPath::new("target/from-parent").unwrap(),
                    content: b"blocked".to_vec(),
                    expected_hash: None,
                })
                .await,
            Err(WorkdirError::Denied(message))
                if message.message.contains("leased to child Workdir tools")
        ));
    }

    #[tokio::test]
    async fn nested_scope_cannot_expand_resolved_policy_to_logical() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("granted")).unwrap();
        let parent = session(root.path());
        let child = parent
            .scope(request("granted", WorkdirToolScopePermission::Read))
            .await
            .unwrap();
        let mut expanded = request(".", WorkdirToolScopePermission::Read);
        expanded.rules[0].symlink_policy = SymlinkPolicy::Logical;

        assert!(matches!(
            child.scope(expanded).await,
            Err(WorkdirError::Denied(message))
                if message.message.contains("exceeds the parent tool scope")
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn provider_scope_allows_read_through_its_logical_symlink_path() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("granted")).unwrap();
        fs::create_dir_all(root.path().join("secret")).unwrap();
        fs::write(root.path().join("secret/key"), "hidden").unwrap();
        symlink("../secret/key", root.path().join("granted/link")).unwrap();
        let parent = session(root.path());
        let mut scope = request("granted", WorkdirToolScopePermission::Read);
        scope.rules[0].symlink_policy = SymlinkPolicy::Logical;
        let child = parent.scope(scope).await.unwrap();

        assert_eq!(child.read(read("link")).await.unwrap().bytes, b"hidden");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn provider_scope_allows_write_through_its_logical_symlink_path() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("granted")).unwrap();
        fs::create_dir_all(root.path().join("secret")).unwrap();
        symlink("../secret", root.path().join("granted/outside")).unwrap();
        let parent = session(root.path());
        let mut scope = request("granted", WorkdirToolScopePermission::Write);
        scope.rules[0].symlink_policy = SymlinkPolicy::Logical;
        let child = parent.scope(scope).await.unwrap();

        child
            .write(write("outside/new", "through-logical-path"))
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("secret/new")).unwrap(),
            "through-logical-path"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_delegation_leases_logical_alias_and_resolved_target() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("granted")).unwrap();
        fs::create_dir_all(root.path().join("secret")).unwrap();
        symlink("../secret", root.path().join("granted/outside")).unwrap();
        let parent = session(root.path());

        let mut scope = request("granted/outside", WorkdirToolScopePermission::Write);
        scope.rules[0].symlink_policy = SymlinkPolicy::Logical;
        let child = parent.scope(scope).await.unwrap();
        child
            .write(write("from-child", "child-authoritative"))
            .await
            .unwrap();
        assert!(matches!(
            parent
                .write(write("secret/parent", "must-be-blocked"))
                .await,
            Err(WorkdirError::Denied(message))
                if message.message.contains("leased to child Workdir tools")
        ));
        assert_eq!(
            fs::read_to_string(root.path().join("secret/from-child")).unwrap(),
            "child-authoritative"
        );
    }

    #[tokio::test]
    async fn write_lease_keeps_typed_parent_writes_exclusive_without_blocking_commands() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("leased")).unwrap();
        fs::create_dir_all(root.path().join("other")).unwrap();
        let parent = session(root.path());
        let child = parent
            .scope(request("leased", WorkdirToolScopePermission::Write))
            .await
            .unwrap();
        assert!(
            child
                .capabilities
                .supports(WorkdirSessionCapability::Command)
        );
        let child_output =
            run_command(&child, "printf child-command", "delegated-child-command").await;
        assert_eq!(child_output.content, "child-command");
        let parent_output = run_command(
            &parent,
            "printf parent-write > leased/from-command; printf parent-command",
            "parent-command-during-child-write",
        )
        .await;
        assert_eq!(parent_output.status, CommandStatus::Completed);
        assert_eq!(parent_output.content, "parent-command");
        assert_eq!(
            fs::read_to_string(root.path().join("leased/from-command")).unwrap(),
            "parent-write"
        );

        assert!(matches!(
            parent.write(write("leased/file", "parent")).await,
            Err(WorkdirError::Denied(_))
        ));
        parent.write(write("other/file", "parent")).await.unwrap();
        child.write(write("file", "child")).await.unwrap();
        child.close().await.unwrap();
        assert!(matches!(
            child
                .start_command(CommandRequest {
                    start_id: uuid::Uuid::now_v7().to_string(),
                    transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                    command: "printf revoked".into(),
                    timeout_secs: 5,

                    cwd: FsPath::root(),

                    tool_call_id: Some("revoked-child-command".into()),
                })
                .await,
            Err(WorkdirError::SessionClosed)
        ));
        parent
            .write(write("leased/parent", "parent"))
            .await
            .unwrap();
        assert!(matches!(
            child.read(read("file")).await,
            Err(WorkdirError::SessionClosed)
        ));
    }

    #[tokio::test]
    async fn sibling_write_scopes_must_not_overlap() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("shared/one")).unwrap();
        fs::create_dir_all(root.path().join("other")).unwrap();
        let parent = session(root.path());
        let first = parent
            .scope(request("shared", WorkdirToolScopePermission::Write))
            .await
            .unwrap();

        assert!(matches!(
            parent
                .scope(request("shared/one", WorkdirToolScopePermission::Write))
                .await,
            Err(WorkdirError::Denied(_))
        ));
        let other = parent
            .scope(request("other", WorkdirToolScopePermission::Write))
            .await
            .unwrap();
        other.close().await.unwrap();
        first.close().await.unwrap();
    }

    #[tokio::test]
    async fn fast_command_keeps_started_output_terminal_event_order() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("work")).unwrap();
        let parent = session(root.path());
        let child = parent
            .scope(request("work", WorkdirToolScopePermission::Write))
            .await
            .unwrap();
        let mut events = child.subscribe_command_events().unwrap();

        let output = run_command(&child.tool_session(), "printf fast-output", "fast-command").await;
        assert_eq!(output.content, "fast-output");

        let mut kinds = Vec::new();
        let mut streamed = String::new();
        while kinds.last().is_none_or(|kind| *kind != "terminal") {
            let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
                .await
                .expect("fast command event timeout")
                .expect("fast command event channel");
            match event {
                CommandEvent::Started { .. } => kinds.push("started"),
                CommandEvent::Output { content, .. } => {
                    kinds.push("output");
                    streamed.push_str(&content);
                }
                CommandEvent::Terminal { .. } => kinds.push("terminal"),
            }
        }
        assert_eq!(kinds.first(), Some(&"started"));
        assert_eq!(kinds.last(), Some(&"terminal"));
        assert_eq!(kinds.iter().filter(|kind| **kind == "started").count(), 1);
        assert!(kinds.contains(&"output"));
        assert!(streamed.contains("fast-output"));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), events.recv())
                .await
                .is_err(),
            "no provider event may follow the terminal event"
        );
        assert!(child.command_snapshot().is_empty());
        child.close().await.unwrap();
    }

    #[tokio::test]
    async fn scoped_command_ceiling_rejects_the_seventeenth_live_command() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("work")).unwrap();
        let parent = session(root.path());
        let child = parent
            .scope(request("work", WorkdirToolScopePermission::Write))
            .await
            .unwrap();
        for index in 0..MAX_SCOPED_COMMANDS {
            child
                .start_command(CommandRequest {
                    start_id: uuid::Uuid::now_v7().to_string(),
                    transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                    command: "sleep 30".into(),
                    timeout_secs: 60,

                    cwd: FsPath::root(),

                    tool_call_id: Some(format!("command-{index}")),
                })
                .await
                .unwrap();
        }

        let error = child
            .start_command(CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                command: "sleep 30".into(),
                timeout_secs: 60,

                cwd: FsPath::root(),

                tool_call_id: Some("command-over-limit".into()),
            })
            .await
            .unwrap_err();
        assert!(matches!(error, WorkdirError::Unavailable(message) if message.contains("limit")));
        child.close().await.unwrap();
    }

    fn cleanup_test_command(command: &str, cwd: &str) -> CommandRequest {
        CommandRequest {
            start_id: uuid::Uuid::now_v7().to_string(),
            command: command.into(),
            timeout_secs: 60,
            transport_byte_budget: 64,
            cwd: fs_path(cwd),
            tool_call_id: None,
        }
    }

    #[tokio::test]
    async fn rejected_start_replay_does_not_launch_and_close_cancels_known_commands() {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let root = TempDir::new().unwrap();
            fs::write(root.path().join("not-a-directory"), "file").unwrap();
            let local = Arc::new(
                LocalWorkdirSession::new(
                    Scope::writable(root.path()).unwrap(),
                    root.path().to_path_buf(),
                )
                .with_command_host(crate::CommandHost::unconfined())
                .unwrap(),
            );
            let parent = WorkdirToolBroker::new(local.clone());
            let scope = || request(".", WorkdirToolScopePermission::Write);
            let child = parent.scope(scope()).await.unwrap();
            let rejected = cleanup_test_command("printf launched > marker", "not-a-directory");
            let first = child.start_command(rejected.clone()).await.unwrap_err();
            assert!(matches!(
                first.classification_source(),
                WorkdirError::OutOfScope(_)
            ));
            // Make a blind retry capable of launching, then demand the same rejection.
            fs::remove_file(root.path().join("not-a-directory")).unwrap();
            fs::create_dir(root.path().join("not-a-directory")).unwrap();
            let replay = child.start_command(rejected.clone()).await.unwrap_err();
            assert_eq!(format!("{first:?}"), format!("{replay:?}"));
            let mut changed = rejected;
            changed.command = "printf replacement".into();
            assert!(matches!(
                child.start_command(changed).await,
                Err(WorkdirError::Conflict(_))
            ));
            let live = child
                .start_command(cleanup_test_command("sleep 30", "."))
                .await
                .unwrap();
            assert_eq!(
                local.command_status(live.clone()).await.unwrap(),
                CommandStatus::Running
            );
            child.close().await.unwrap();
            assert_eq!(
                local.command_status(live).await.unwrap(),
                CommandStatus::Cancelled
            );
            assert!(!child.cleanup_pending.load(Ordering::Acquire));
            assert!(!root.path().join("not-a-directory/marker").exists());
            let replacement = parent.scope(scope()).await.unwrap();
            replacement.close().await.unwrap();
            local.close().await.unwrap();
        })
        .await
        .expect("bounded rejected-start cleanup");
    }

    #[tokio::test]
    async fn unknown_start_recovery_error_still_cancels_all_known_commands_and_retains_lease() {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let root = TempDir::new().unwrap();
            let local = Arc::new(
                LocalWorkdirSession::new(
                    Scope::writable(root.path()).unwrap(),
                    root.path().to_path_buf(),
                )
                .with_command_host(crate::CommandHost::unconfined())
                .unwrap(),
            );
            let (entered, _) = tokio::sync::watch::channel(false);
            let source = Arc::new(BlockingWriteSession {
                inner: local.clone(),
                entered,
                release: Arc::new(tokio::sync::Notify::new()),
                block_next_write: AtomicBool::new(false),
                fail_command_recovery: AtomicBool::new(true),
                unknown_start_requests: Mutex::new(Vec::new()),
            });
            let parent = WorkdirToolBroker::new(source.clone());
            let scope = || request(".", WorkdirToolScopePermission::Write);
            let child = parent.scope(scope()).await.unwrap();
            let unknown = cleanup_test_command("sleep 30; : unknown-start", ".");
            assert!(matches!(
                child.start_command(unknown.clone()).await,
                Err(WorkdirError::OutcomeUnknown(_))
            ));
            assert!(matches!(
                child.start_command(unknown.clone()).await,
                Err(WorkdirError::OutcomeUnknown(_))
            ));
            let mut changed = unknown.clone();
            changed.command = "printf replacement".into();
            assert!(matches!(
                child.start_command(changed).await,
                Err(WorkdirError::Conflict(_))
            ));
            let mut known = Vec::new();
            for _ in 0..2 {
                known.push(
                    child
                        .start_command(cleanup_test_command("sleep 30", "."))
                        .await
                        .unwrap(),
                );
            }
            assert!(matches!(
                child.close().await,
                Err(WorkdirError::OutcomeUnknown(_))
            ));
            for live in known {
                assert_eq!(
                    local.command_status(live).await.unwrap(),
                    CommandStatus::Cancelled
                );
            }
            assert!(child.cleanup_pending.load(Ordering::Acquire));
            assert!(parent.scope(scope()).await.is_err());
            assert!(matches!(
                child
                    .broker
                    .authority
                    .command_starts
                    .lock()
                    .unwrap()
                    .get(&unknown.start_id)
                    .unwrap()
                    .outcome,
                ScopedCommandStartOutcome::Pending
            ));
            // Recovery can later return the original handle, never a replacement UUID.
            source.fail_command_recovery.store(false, Ordering::Release);
            child.close().await.unwrap();
            let requests = source.unknown_start_requests.lock().unwrap();
            assert!(requests.len() >= 4);
            assert!(requests.iter().all(|request| request == &requests[0]));
            let outcome = child
                .broker
                .authority
                .command_starts
                .lock()
                .unwrap()
                .get(&unknown.start_id)
                .unwrap()
                .outcome
                .clone();
            let ScopedCommandStartOutcome::Accepted(recovered) = outcome else {
                panic!("original start must be recovered");
            };
            assert_eq!(
                local.command_status(recovered).await.unwrap(),
                CommandStatus::Cancelled
            );
            drop(requests);
            let replacement = parent.scope(scope()).await.unwrap();
            replacement.close().await.unwrap();
            local.close().await.unwrap();
        })
        .await
        .expect("bounded unknown-start cleanup");
    }

    #[tokio::test]
    async fn close_serializes_with_inflight_command_admission() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("work")).unwrap();
        let parent = session(root.path());
        let child = Arc::new(
            parent
                .scope(request("work", WorkdirToolScopePermission::Write))
                .await
                .unwrap(),
        );
        let gate = Arc::new(TestCommandStartGate {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        *child.broker.authority.command_start_gate.lock().unwrap() = Some(gate.clone());
        let entered = gate.entered.notified();
        let command_child = child.clone();
        let command = tokio::spawn(async move {
            command_child
                .start_command(CommandRequest {
                    start_id: uuid::Uuid::now_v7().to_string(),
                    transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                    command: "sleep 30".into(),
                    timeout_secs: 60,

                    cwd: FsPath::root(),

                    tool_call_id: Some("racing-command".into()),
                })
                .await
        });
        entered.await;
        // Drop the caller while provider admission is still in progress.
        // The session-owned start task must finish registration for close.
        command.abort();
        let close_child = child.clone();
        let mut close = tokio::spawn(async move { close_child.close().await });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut close)
                .await
                .is_err(),
            "close must wait for command admission to commit or fail"
        );

        gate.release.notify_one();
        assert!(command.await.unwrap_err().is_cancelled());
        close.await.unwrap().unwrap();
        assert!(!child.is_active());
        assert!(
            child
                .broker
                .authority
                .owned_commands
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn closing_scope_cancels_and_terminalizes_owned_commands() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("work")).unwrap();
        let parent = session(root.path());
        let child = parent
            .scope(request("work", WorkdirToolScopePermission::Write))
            .await
            .unwrap();
        let mut events = child.subscribe_command_events().unwrap();
        let handle = child
            .start_command(CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                command: "sleep 30; printf leaked > marker".into(),
                timeout_secs: 60,

                cwd: FsPath::root(),

                tool_call_id: Some("owned-command".into()),
            })
            .await
            .unwrap();
        assert!(matches!(
            events.recv().await.unwrap(),
            CommandEvent::Started { .. }
        ));

        child.close().await.unwrap();

        assert!(matches!(
            parent.command_status(handle).await,
            Ok(CommandStatus::Cancelled | CommandStatus::Completed | CommandStatus::Failed)
                | Err(WorkdirError::UnknownCommand(_))
        ));
        assert!(!root.path().join("work/marker").exists());
        let terminal = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if let CommandEvent::Terminal { .. } = events.recv().await.unwrap() {
                    break;
                }
            }
        })
        .await;
        assert!(
            terminal.is_ok(),
            "scope close must publish terminal command telemetry"
        );
    }

    #[tokio::test]
    async fn nested_delegation_is_attenuated_and_parent_revocation_cascades() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("docs/sub")).unwrap();
        fs::create_dir_all(root.path().join("docs/peer")).unwrap();
        fs::write(root.path().join("docs/sub/a"), "a").unwrap();
        fs::write(root.path().join("docs/peer/b"), "b").unwrap();
        let root_session = session(root.path());
        let child = root_session
            .scope(request("docs", WorkdirToolScopePermission::Read))
            .await
            .unwrap();
        let nested = child
            .scope(request("docs/sub", WorkdirToolScopePermission::Read))
            .await
            .unwrap();

        nested.read(read("a")).await.unwrap();
        assert!(
            child
                .scope(request("other", WorkdirToolScopePermission::Read))
                .await
                .is_err()
        );
        assert!(
            child
                .scope(request("docs/sub", WorkdirToolScopePermission::Write))
                .await
                .is_err()
        );

        child.close().await.unwrap();
        assert!(matches!(
            nested.read(read("a")).await,
            Err(WorkdirError::SessionClosed)
        ));
    }

    #[tokio::test]
    async fn nested_write_leases_do_not_block_command_capable_ancestors() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("docs/sub")).unwrap();
        let root_session = session(root.path());
        let child = root_session
            .scope(request("docs", WorkdirToolScopePermission::Write))
            .await
            .unwrap();
        let nested = child
            .scope(request("docs/sub", WorkdirToolScopePermission::Write))
            .await
            .unwrap();

        for (session, label) in [
            (root_session.tool_session(), "root"),
            (child.tool_session(), "child"),
            (nested.tool_session(), "nested"),
        ] {
            let output = run_command(
                &session,
                format!("printf {label}"),
                format!("{label}-command-during-nested-write"),
            )
            .await;
            assert_eq!(output.status, CommandStatus::Completed);
            assert_eq!(output.content, label);
        }

        assert!(matches!(
            root_session.write(write("docs/root", "blocked")).await,
            Err(WorkdirError::Denied(_))
        ));
        assert!(matches!(
            child.write(write("sub/child", "blocked")).await,
            Err(WorkdirError::Denied(_))
        ));
        nested.write(write("nested", "allowed")).await.unwrap();

        nested.close().await.unwrap();
        child.close().await.unwrap();
    }

    #[tokio::test]
    async fn broker_router_delegates_multiple_aliases_without_namespace_mixing() {
        let left = TempDir::new().unwrap();
        let right = TempDir::new().unwrap();
        fs::write(left.path().join("same.txt"), "left").unwrap();
        fs::write(right.path().join("same.txt"), "right").unwrap();
        let sessions = Arc::new(crate::WorkdirSessionRouter::new());
        sessions
            .attach(
                crate::WorkdirAttachmentAlias::new("left").unwrap(),
                Arc::new(crate::LocalWorkdirSession::new(
                    manifest::Scope::writable(left.path()).unwrap(),
                    left.path().to_path_buf(),
                )),
            )
            .unwrap();
        sessions
            .attach(
                crate::WorkdirAttachmentAlias::new("right").unwrap(),
                Arc::new(crate::LocalWorkdirSession::new(
                    manifest::Scope::writable(right.path()).unwrap(),
                    right.path().to_path_buf(),
                )),
            )
            .unwrap();
        let brokers = WorkdirToolBrokerRouter::new(sessions);
        let leases = brokers
            .scope(vec![
                (
                    crate::WorkdirAttachmentAlias::new("left").unwrap(),
                    request("", WorkdirToolScopePermission::Read),
                ),
                (
                    crate::WorkdirAttachmentAlias::new("right").unwrap(),
                    request("", WorkdirToolScopePermission::Read),
                ),
            ])
            .await
            .unwrap();

        let child = leases.session_router();
        let left_content = child
            .resolve(Some("left"))
            .unwrap()
            .session
            .read(read("same.txt"))
            .await
            .unwrap();
        let right_content = child
            .resolve(Some("right"))
            .unwrap()
            .session
            .read(read("same.txt"))
            .await
            .unwrap();
        assert_eq!(left_content.bytes, b"left");
        assert_eq!(right_content.bytes, b"right");
        assert!(child.resolve(None).is_err());

        leases.close().await.unwrap();
        assert!(!leases.is_active());
    }

    #[tokio::test]
    async fn closing_parent_invalidates_scoped_tools() {
        let root = TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("docs")).unwrap();
        fs::write(root.path().join("docs/a"), "a").unwrap();
        let parent = session(root.path());
        let child = parent
            .scope(request("docs", WorkdirToolScopePermission::Read))
            .await
            .unwrap();

        parent.close().await.unwrap();
        assert!(matches!(
            parent
                .start_command(CommandRequest {
                    start_id: uuid::Uuid::now_v7().to_string(),
                    transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                    command: "printf closed".into(),
                    timeout_secs: 5,

                    cwd: FsPath::root(),

                    tool_call_id: Some("closed-parent-command".into()),
                })
                .await,
            Err(WorkdirError::SessionClosed)
        ));
        let child_result = child.read(read("a")).await;
        assert!(
            matches!(child_result, Err(WorkdirError::SessionClosed)),
            "child result after parent close: {child_result:?}"
        );
    }
    #[tokio::test]
    async fn scoped_byte_cursor_survives_partial_ack_then_revocation_and_terminal_retry() {
        let root = TempDir::new().unwrap();
        fs::create_dir(root.path().join("child")).unwrap();
        let parent = session(root.path());
        let child = parent
            .scope(request("child", WorkdirToolScopePermission::Write))
            .await
            .unwrap();
        let tool = child.tool_session();
        let handle = tool
            .start_command(CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                command: "printf ready; exec yes x".into(),
                timeout_secs: 10,
                cwd: FsPath::root(),
                tool_call_id: None,
            })
            .await
            .unwrap();
        let mut cursor = 0;
        for _ in 0..2 {
            let page = tool
                .command_output(CommandOutputRequest {
                    handle: handle.clone(),
                    cursor,
                    limit: 1,
                    wait: true,
                })
                .await
                .unwrap();
            cursor = page.next_cursor;
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), child.close())
            .await
            .unwrap()
            .unwrap();
        assert!(
            tool.command_output(CommandOutputRequest {
                handle,
                cursor,
                limit: 1,
                wait: false
            })
            .await
            .is_err()
        );
        let handle = parent
            .start_command(CommandRequest {
                start_id: uuid::Uuid::now_v7().to_string(),
                transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                command: "printf parent".into(),
                timeout_secs: 5,
                cwd: FsPath::root(),
                tool_call_id: None,
            })
            .await
            .unwrap();
        let mut cursor = 0;
        loop {
            let request = CommandOutputRequest {
                handle: handle.clone(),
                cursor,
                limit: 1024,
                wait: true,
            };
            let page = parent.command_output(request.clone()).await.unwrap();
            assert_eq!(parent.command_output(request).await.unwrap(), page);
            cursor = page.next_cursor;
            if page.terminal.is_some() {
                break;
            }
        }
    }
    #[tokio::test]
    async fn scoped_terminal_response_loss_replays_without_duplicate_capture_and_rejects_invalid_cursors()
     {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let root = TempDir::new().unwrap();
            fs::create_dir(root.path().join("child")).unwrap();
            let parent = session(root.path());
            let child = parent
                .scope(request("child", WorkdirToolScopePermission::Write))
                .await
                .unwrap();
            let tool = child.tool_session();
            let handle = tool
                .start_command(CommandRequest {
                    start_id: uuid::Uuid::now_v7().to_string(),
                    transport_byte_budget: crate::MAX_COMMAND_TRANSPORT_BYTES,
                    command: "printf abcdef".into(),
                    timeout_secs: 5,
                    cwd: FsPath::root(),
                    tool_call_id: None,
                })
                .await
                .unwrap();
            let mut cursor = 0;
            let mut captured = Vec::new();
            let terminal_request = loop {
                let request = CommandOutputRequest {
                    handle: handle.clone(),
                    cursor,
                    limit: 2,
                    wait: true,
                };
                // Simulate losing each produced HTTP response, including terminal:
                // append only the retried page, never both copies.
                let lost = tool.command_output(request.clone()).await.unwrap();
                let replay = tool.command_output(request.clone()).await.unwrap();
                assert_eq!(replay, lost);
                for chunk in &replay.chunks {
                    captured.extend_from_slice(&chunk.bytes);
                }
                cursor = replay.next_cursor;
                if let Some(terminal) = replay.terminal {
                    assert_eq!(terminal.status, CommandStatus::Completed);
                    break request;
                }
            };
            assert_eq!(captured, b"abcdef");
            assert!(
                !child
                    .broker
                    .authority
                    .owned_commands
                    .lock()
                    .unwrap()
                    .contains(&handle.0)
            );
            assert!(
                child
                    .broker
                    .authority
                    .command_reads
                    .lock()
                    .unwrap()
                    .contains_key(&handle.0)
            );
            assert_eq!(
                tool.command_status(handle.clone()).await.unwrap(),
                CommandStatus::Completed
            );
            for invalid in [0, cursor + 1] {
                assert!(
                    tool.command_output(CommandOutputRequest {
                        handle: handle.clone(),
                        cursor: invalid,
                        limit: 2,
                        wait: false
                    })
                    .await
                    .is_err()
                );
            }
            // Invalid cursor requests do not destroy the retained terminal page.
            assert!(
                tool.command_output(terminal_request)
                    .await
                    .unwrap()
                    .terminal
                    .is_some()
            );
            child.close().await.unwrap();
            assert!(
                tool.command_output(CommandOutputRequest {
                    handle,
                    cursor,
                    limit: 2,
                    wait: false
                })
                .await
                .is_err()
            );
        })
        .await
        .expect("bounded scoped terminal replay");
    }
}

impl ScopedWorkdirSession {
    async fn start_command_owned(
        &self,
        mut request: CommandRequest,
    ) -> Result<CommandHandle, WorkdirError> {
        let _admission_guard = self.close_lock.lock().await;
        // Command is an explicit capability, not a typed path mutation. We
        // intentionally keep an ancestor's Command capability available while
        // a child holds a write scope; only typed Write/Edit operations use the
        // best-effort overlapping-path guard below.
        self.ensure_command()?;
        let original = request.clone();
        let prior = self
            .command_starts
            .lock()
            .unwrap()
            .get(&request.start_id)
            .cloned();
        if let Some(prior) = &prior {
            if prior.original != original {
                return Err(WorkdirError::Conflict(
                    "command start_id was used with a different request".into(),
                ));
            }
            match &prior.outcome {
                ScopedCommandStartOutcome::Accepted(handle) => return Ok(handle.clone()),
                ScopedCommandStartOutcome::Rejected(error) => {
                    return Err(
                        definitive_start_rejection(error).expect("retained definitive rejection")
                    );
                }
                ScopedCommandStartOutcome::Pending => {}
            }
        } else if self.command_starts.lock().unwrap().len() >= 4096 {
            return Err(WorkdirError::Unavailable(
                "scope command start identity capacity reached".into(),
            ));
        }
        request.validate()?;
        #[cfg(test)]
        {
            let gate = self
                .command_start_gate
                .lock()
                .expect("command start gate mutex poisoned")
                .clone();
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
        }
        if prior.is_none()
            && self.scope.is_some()
            && self
                .owned_commands
                .lock()
                .expect("scoped command set mutex poisoned")
                .len()
                >= MAX_SCOPED_COMMANDS
        {
            return Err(WorkdirError::Unavailable(format!(
                "scoped command limit of {MAX_SCOPED_COMMANDS} is reached"
            )));
        }
        let tool_call_id = request.tool_call_id.clone();
        request.cwd = self
            .resolve_operation_path(&request.cwd, WorkdirToolScopePermission::Read)
            .await?;
        self.ensure_path(&request.cwd, WorkdirToolScopePermission::Read)?;
        if let Some(tool_call_id) = &tool_call_id {
            self.starting_tool_calls
                .lock()
                .expect("starting tool call mutex poisoned")
                .insert(tool_call_id.clone());
        }
        // A private provider UUID prevents a sibling knowing the caller UUID
        // from recovering or adopting this command through its own scope.
        let recovering = prior.is_some();
        request = if let Some(prior) = prior {
            prior.provider
        } else {
            request.start_id = uuid::Uuid::now_v7().to_string();
            self.command_starts.lock().unwrap().insert(
                original.start_id.clone(),
                ScopedCommandStart {
                    original: original.clone(),
                    provider: request.clone(),
                    outcome: ScopedCommandStartOutcome::Pending,
                },
            );
            request
        };
        let handle = match self.source.start_command(request).await {
            Ok(handle) => handle,
            Err(error) => {
                // A later denial cannot settle an earlier unknown acceptance.
                if !recovering && let Some(rejection) = definitive_start_rejection(&error) {
                    self.command_starts
                        .lock()
                        .unwrap()
                        .get_mut(&original.start_id)
                        .unwrap()
                        .outcome = ScopedCommandStartOutcome::Rejected(Arc::new(rejection));
                }
                if let Some(tool_call_id) = &tool_call_id {
                    self.starting_tool_calls
                        .lock()
                        .expect("starting tool call mutex poisoned")
                        .remove(tool_call_id);
                }
                return Err(if recovering {
                    unresolved_start_recovery(error)
                } else {
                    error
                });
            }
        };
        self.command_starts
            .lock()
            .unwrap()
            .get_mut(&original.start_id)
            .unwrap()
            .outcome = ScopedCommandStartOutcome::Accepted(handle.clone());
        let mut owned = self
            .owned_commands
            .lock()
            .expect("scoped command set mutex poisoned");
        owned.insert(handle.0.clone());
        {
            let mut reads = self
                .command_reads
                .lock()
                .expect("command cursor mutex poisoned");
            if reads.len() >= 64 {
                reads.retain(|id, _| owned.contains(id));
            }
            reads
                .entry(handle.0.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(0)));
        }
        if let Some(tool_call_id) = &tool_call_id {
            self.starting_tool_calls
                .lock()
                .expect("starting tool call mutex poisoned")
                .remove(tool_call_id);
        }
        let pending = self
            .pending_command_events
            .lock()
            .expect("pending scoped command event mutex poisoned")
            .remove(&handle.0)
            .unwrap_or_default();
        drop(owned);
        if !pending
            .iter()
            .any(|event| matches!(event, CommandEvent::Started { .. }))
        {
            publish_owned_command_event(
                &self.command_events,
                &self.forwarded_starts,
                &self.forwarded_terminals,
                CommandEvent::Started {
                    command_id: handle.0.clone(),
                    tool_call_id,
                    observed_at_ms: unix_timestamp_ms(),
                },
            );
        }
        for event in pending {
            publish_owned_command_event(
                &self.command_events,
                &self.forwarded_starts,
                &self.forwarded_terminals,
                event,
            );
        }
        Ok(handle)
    }

    async fn recover_pending_starts(&self) -> Result<(), WorkdirError> {
        let pending = self
            .command_starts
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, start)| matches!(start.outcome, ScopedCommandStartOutcome::Pending))
            .map(|(id, start)| (id.clone(), start.provider.clone()))
            .collect::<Vec<_>>();
        let mut first_error = None;
        for (id, request) in pending {
            // Exact identity recovery only: never generate another UUID here.
            let handle = match self.source.start_command(request).await {
                Ok(handle) => handle,
                Err(error) => {
                    first_error.get_or_insert_with(|| unresolved_start_recovery(error));
                    continue;
                }
            };
            self.owned_commands.lock().unwrap().insert(handle.0.clone());
            self.command_reads
                .lock()
                .unwrap()
                .entry(handle.0.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(0)));
            self.command_starts
                .lock()
                .unwrap()
                .get_mut(&id)
                .unwrap()
                .outcome = ScopedCommandStartOutcome::Accepted(handle);
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}
