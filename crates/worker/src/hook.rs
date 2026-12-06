//! Worker-layer hook infrastructure
//!
//! Hooks are the **public** orchestration extension point. They receive
//! event-specific context values about each event in the Engine execution loop
//! and return a safe public control-flow action. Contexts may carry narrow
//! host-created handles for approved side effects; hook return values remain
//! flow-control decisions only.
//!
//! Hooks intentionally cannot mutate the Engine's context, history, tool
//! call, or tool result. Internal mechanisms that need such access (e.g.
//! notification injection and output truncation) implement
//! `agen::Interceptor` directly inside Worker, never via this trait.
//!
//! This separation lets Hooks be exposed safely to user-facing
//! extension surfaces (scripting, plugins) in the future without
//! exposing the underlying mutable state.

use std::ops::Deref;
use std::sync::{Arc, Mutex};

use agen::interceptor::{
    PostToolAction, PreRequestAction, PreToolAction, PromptAction, TurnEndAction,
};
use agen::tool::{ToolOutput, ToolResult};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(test)]
use session_store::SystemItem;
use session_store::SystemReminder;
use thiserror::Error;

use crate::SessionEntryRef;

const HOOK_DIAGNOSTIC_MAX_BYTES: usize = 1_024;

/// Failure category exposed by the safe Worker hook boundary.
///
/// Categories are intentionally closed and payload-free so extensions cannot
/// smuggle provider, credential, or history data into diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookErrorCategory {
    InvalidInput,
    Dependency,
    Timeout,
    Cancelled,
    Trap,
    ScopeDisposed,
    Internal,
}

/// Bounded hook callback failure. Raw tool arguments, output, prompts, and
/// credentials must never be placed in `diagnostic`.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("{category:?}: {diagnostic}")]
pub struct HookError {
    pub category: HookErrorCategory,
    pub diagnostic: String,
}

impl HookError {
    pub fn new(category: HookErrorCategory, diagnostic: impl Into<String>) -> Self {
        Self {
            category,
            diagnostic: bounded_utf8(diagnostic.into(), HOOK_DIAGNOSTIC_MAX_BYTES),
        }
    }
}

/// Failure behavior declared when a hook is registered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookFailurePolicy {
    /// Gate the current operation when the hook cannot decide safely.
    FailClosed,
    /// Keep the already-authorized operation moving and emit a diagnostic.
    FailOpenWithDiagnostic,
    /// Keep committed state intact and mark the failure for operator attention.
    AttentionRequired,
}

const DEFAULT_HOOK_TIMEOUT_MS: u64 = 30_000;
const MAX_HOOK_TIMEOUT_MS: u64 = 120_000;

/// Host-enforced execution and failure budget for one hook registration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookExecutionPolicy {
    pub failure: HookFailurePolicy,
    pub timeout_ms: u64,
}

impl HookExecutionPolicy {
    pub const fn new(failure: HookFailurePolicy, timeout_ms: u64) -> Self {
        Self {
            failure,
            timeout_ms,
        }
    }

    pub const fn fail_closed() -> Self {
        Self::new(HookFailurePolicy::FailClosed, DEFAULT_HOOK_TIMEOUT_MS)
    }

    fn validate(self) -> Result<Self, HookError> {
        if self.timeout_ms == 0 || self.timeout_ms > MAX_HOOK_TIMEOUT_MS {
            return Err(HookError::new(
                HookErrorCategory::InvalidInput,
                format!("hook timeout_ms must be within 1..={MAX_HOOK_TIMEOUT_MS}"),
            ));
        }
        Ok(self)
    }
}

fn bounded_utf8(mut value: String, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
    value
}

/// Hook-facing prompt-submit action.
///
/// A strict subset of [`PromptAction`]: Hooks may continue or cancel
/// the submit, but cannot inject items into history. The
/// `ContinueWith(Vec<Item>)` variant is reserved for the internal
/// `Interceptor` so that Hook (the public extension surface) stays
/// read-only by construction (see module-level doc).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookPromptAction {
    /// Proceed normally.
    Continue,
    /// Cancel this submitted prompt with a reason.
    Cancel(String),
}

impl From<HookPromptAction> for PromptAction {
    fn from(action: HookPromptAction) -> Self {
        match action {
            HookPromptAction::Continue => PromptAction::Continue,
            HookPromptAction::Cancel(reason) => PromptAction::Cancel(reason),
        }
    }
}

/// Hook-facing pre-LLM-request action.
///
/// Public hooks may observe the request boundary, cancel the run, or yield
/// control back to the caller. They cannot return
/// `PreRequestAction::ContinueWith(Vec<Item>)`; model-visible request/history
/// additions must use durable host-owned paths such as notifications or
/// system-item commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookPreRequestAction {
    /// Proceed normally.
    Continue,
    /// Cancel the run with a reason.
    Cancel(String),
    /// Yield control to the caller for host-owned processing/resume.
    Yield,
}

impl From<HookPreRequestAction> for PreRequestAction {
    fn from(action: HookPreRequestAction) -> Self {
        match action {
            HookPreRequestAction::Continue => PreRequestAction::Continue,
            HookPreRequestAction::Cancel(reason) => PreRequestAction::Cancel(reason),
            HookPreRequestAction::Yield => PreRequestAction::Yield,
        }
    }
}

/// Hook-facing pre-tool-call action.
///
/// Hooks may continue, pause/abort the call, or deny it with an error
/// string that Worker converts into a synthetic tool result for the current
/// tool call. Hooks cannot express the internal no-result skip path, mutate
/// the tool call arguments, or construct arbitrary `ToolResult` values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookPreToolAction {
    /// Proceed with tool execution.
    Continue,
    /// Deny this tool call and commit a synthetic error result.
    Deny(String),
    /// Abort the entire run.
    Abort(String),
    /// Pause execution.
    Pause,
}

impl HookPreToolAction {
    pub(crate) fn into_worker_action(self, call_id: String) -> PreToolAction {
        match self {
            HookPreToolAction::Continue => PreToolAction::Continue,
            HookPreToolAction::Deny(reason) => {
                PreToolAction::SyntheticResult(ToolResult::error(call_id, reason))
            }
            HookPreToolAction::Abort(reason) => PreToolAction::Abort(reason),
            HookPreToolAction::Pause => PreToolAction::Pause,
        }
    }
}

/// Hook-facing post-tool-call action.
///
/// Post-tool hooks are observational except that they may abort the run. They
/// cannot rewrite the tool output; adding an explicit bounded transform would
/// require a separate safe public type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookPostToolAction {
    /// Proceed normally.
    Continue,
    /// Abort the entire run.
    Abort(String),
}

impl From<HookPostToolAction> for PostToolAction {
    fn from(action: HookPostToolAction) -> Self {
        match action {
            HookPostToolAction::Continue => PostToolAction::Continue,
            HookPostToolAction::Abort(reason) => PostToolAction::Abort(reason),
        }
    }
}

/// Hook-facing turn-end action.
///
/// Turn-end hooks may observe a completed turn and optionally pause further
/// execution. They cannot return
/// `TurnEndAction::ContinueWithMessages(Vec<Item>)`; public hooks must not
/// append arbitrary model-visible messages at turn boundaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookTurnEndAction {
    /// Finish the turn normally.
    Finish,
    /// Pause execution.
    Pause,
}

impl From<HookTurnEndAction> for TurnEndAction {
    fn from(action: HookTurnEndAction) -> Self {
        match action {
            HookTurnEndAction::Finish => TurnEndAction::Finish,
            HookTurnEndAction::Pause => TurnEndAction::Pause,
        }
    }
}

// =============================================================================
// Hook context handles
// =============================================================================

/// Host-created handle for appending approved durable [`session_store::SystemItem`] requests.
///
/// Hook code can use this handle only when the Worker host includes it in an
/// event-specific context. The handle queues typed requests; the host drains the
/// queue, commits each entry through `LogEntry::AnnotatedSystemItem`, and only then makes
/// the matching system message visible to the model. It deliberately exposes no
/// raw `agen::Item`, history writer, event sender, `Worker`, `Engine`, or
/// notification buffer.
pub struct SystemItemAppendHandle {
    pending: Arc<Mutex<Vec<session_store::LoggedSystemHistoryEntry>>>,
}

impl SystemItemAppendHandle {
    pub(crate) fn new(pending: Arc<Mutex<Vec<session_store::LoggedSystemHistoryEntry>>>) -> Self {
        Self { pending }
    }

    /// Queue a task-inactivity reminder for durable model-visible append.
    ///
    /// The body is committed verbatim as the typed item's system-message text.
    pub fn append_task_reminder(&self, body: impl Into<String>) {
        let item = SystemReminder::task_inactivity(body).into_system_item();
        self.pending
            .lock()
            .expect("system-item append queue poisoned")
            .push(session_store::LoggedSystemHistoryEntry {
                item,
                metadata: crate::session_history::metadata(
                    session_store::LoggedSessionHistoryOrigin::BackendInstruction {
                        operation_id: None,
                    },
                    None,
                ),
            });
    }

    /// Queue producer-validated System context. Metadata and body are committed together.
    /// The Host exposes this capability only at a pre-request boundary.
    pub fn append_input(&self, input: session_store::LoggedSystemHistoryEntry) {
        self.pending
            .lock()
            .expect("system-item append queue poisoned")
            .push(input);
    }
}

/// Host-created narrow append authority exposed only at a restore lifecycle
/// boundary. No model-facing tool receives this capability.
pub struct RestoreSystemItemAppendHandle {
    pending: Arc<Mutex<Vec<session_store::LoggedSystemHistoryEntry>>>,
}

impl RestoreSystemItemAppendHandle {
    pub(crate) fn new(pending: Arc<Mutex<Vec<session_store::LoggedSystemHistoryEntry>>>) -> Self {
        Self { pending }
    }

    /// Queue producer-validated System context at the Host restore boundary.
    pub fn append_input(&self, input: session_store::LoggedSystemHistoryEntry) {
        self.pending
            .lock()
            .expect("restore system-item append queue poisoned")
            .push(input);
    }
}

// =============================================================================
// Hook input summary/context types (read-only)
// =============================================================================

/// Information passed to `OnPromptSubmit` hooks.
pub struct PromptSubmitInfo {
    /// Concatenated text content of the user's input message.
    pub input_text: String,
    /// 0-based turn index this prompt opens.
    pub turn_index: usize,
}

/// Summary information included in `PreLlmRequest` contexts.
pub struct PreRequestInfo {
    /// Number of items currently in the Engine context.
    pub item_count: usize,
    /// Most recently observed `input_tokens` from the LLM provider.
    /// `None` when the Worker has no compaction state attached, or when
    /// no LLM call has completed yet.
    pub estimated_tokens: Option<u64>,
    /// Current turn index (0-based).
    pub turn_index: usize,
    /// Tool calls already executed in this turn.
    pub tool_calls_this_turn: usize,
}

/// Context passed to `PreLlmRequest` hooks.
///
/// The summary remains read-only. When the host grants durable system-item
/// append authority for this request, `system_items()` exposes a typed append
/// handle; otherwise it returns `None` and hooks cannot produce model-visible
/// additions.
pub struct PreRequestContext {
    info: PreRequestInfo,
    system_items: Option<SystemItemAppendHandle>,
}

impl PreRequestContext {
    pub(crate) fn new(info: PreRequestInfo, system_items: Option<SystemItemAppendHandle>) -> Self {
        Self { info, system_items }
    }

    /// Read-only request summary.
    pub fn info(&self) -> &PreRequestInfo {
        &self.info
    }

    /// Host-provided durable system-item append handle, when available.
    pub fn system_items(&self) -> Option<&SystemItemAppendHandle> {
        self.system_items.as_ref()
    }
}

impl Deref for PreRequestContext {
    type Target = PreRequestInfo;

    fn deref(&self) -> &Self::Target {
        &self.info
    }
}

/// Read-only request shape; the shared tool view includes Feature-installed definitions
/// without exposing registration or execution authority to hooks.
#[derive(Clone)]
pub struct RequestShape {
    system_prompt: String,
    tools: agen::tool_server::ToolServerHandle,
}

impl RequestShape {
    pub(crate) fn new(system_prompt: String, tools: agen::tool_server::ToolServerHandle) -> Self {
        Self {
            system_prompt,
            tools,
        }
    }

    fn estimated_tokens(&self) -> Result<u64, HookError> {
        let tools = serde_json::to_vec(&self.tools.tool_definitions_sorted()).map_err(|_| {
            HookError::new(
                HookErrorCategory::Dependency,
                "could not account for request tool definitions",
            )
        })?;
        Ok((self.system_prompt.len().saturating_add(tools.len()) as u64).div_ceil(4))
    }
}

/// Final request boundary after ordinary pre-request contributions. The Host renders
/// notifications for accounting, queues them in the ordinary NotifyBuffer, and commits
/// them before the same provider request. Limits also cover later hooks' notifications.
/// No history payload, Engine, writer, or raw notification buffer is exposed.
pub struct RequestReadyContext {
    input_tokens: u64,
    measured: bool,
    shape: Option<RequestShape>,
    prompts: Arc<crate::prompt::catalog::PromptCatalog>,
    can_notify: bool,
    state: Mutex<RequestReadyState>,
}

#[derive(Default)]
struct RequestReadyState {
    notifications: Vec<crate::ipc::notify_buffer::PendingNotify>,
    notification_tokens: u64,
    limits: Vec<(u64, u64, Arc<std::sync::atomic::AtomicU64>)>,
}

/// A request's observed input budget. Host finalization updates occupancy after all
/// notifications, so subsequent pre-tool safety checks see the complete request.
#[derive(Clone)]
pub struct RequestInputBudget {
    maximum: u64,
    occupancy: Arc<std::sync::atomic::AtomicU64>,
}

impl RequestInputBudget {
    pub fn input_tokens(&self) -> u64 {
        self.occupancy.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn remaining_tokens(&self) -> u64 {
        self.maximum.saturating_sub(self.input_tokens())
    }
}

impl RequestReadyContext {
    pub(crate) fn new(
        input_tokens: u64,
        measured: bool,
        shape: Option<RequestShape>,
        prompts: Arc<crate::prompt::catalog::PromptCatalog>,
        can_notify: bool,
    ) -> Self {
        Self {
            input_tokens,
            measured,
            shape,
            prompts,
            can_notify,
            state: Mutex::new(RequestReadyState::default()),
        }
    }

    /// Register a hard limit for the complete request and return current occupancy.
    /// Provider measurements already include system/tools, so do not double charge.
    pub fn enforce_input_limit(&self, maximum: u64) -> Result<RequestInputBudget, HookError> {
        let shape_tokens = if self.measured {
            0
        } else {
            self.shape
                .as_ref()
                .ok_or_else(|| {
                    HookError::new(
                        HookErrorCategory::Dependency,
                        "request shape is unavailable for input accounting",
                    )
                })?
                .estimated_tokens()?
        };
        let mut state = self.state.lock().expect("request-ready state poisoned");
        let occupancy = Arc::new(std::sync::atomic::AtomicU64::new(
            self.input_tokens
                .saturating_add(shape_tokens)
                .saturating_add(state.notification_tokens),
        ));
        state
            .limits
            .push((maximum, shape_tokens, occupancy.clone()));
        Ok(RequestInputBudget { maximum, occupancy })
    }

    /// Queue an internal notification, charging its actual notify wrapper against
    /// registered limits. Acceptance is not delivery: Host commit must still succeed.
    pub fn notify(&self, message: String) -> Result<u64, HookError> {
        if !self.can_notify {
            return Err(HookError::new(
                HookErrorCategory::Dependency,
                "durable notification append authority is unavailable",
            ));
        }
        let entry = crate::ipc::notify_buffer::PendingNotify::Notify {
            message,
            notification_commit: None,
            history_provenance: Some(
                session_store::LoggedSessionHistoryOrigin::BackendInstruction {
                    operation_id: None,
                },
            ),
        };
        let item = crate::ipc::notify_buffer::build_system_item_with_provenance(
            &entry,
            &self.prompts,
            None,
        )
        .map_err(|_| {
            HookError::new(
                HookErrorCategory::Dependency,
                "could not render notify_wrapper",
            )
        })?;
        let tokens = agen::token_counter::item_bytes(&item.to_history_item()).div_ceil(4);
        let mut state = self.state.lock().expect("request-ready state poisoned");
        let added = state.notification_tokens.saturating_add(tokens);
        if state.limits.iter().any(|(maximum, shape, _)| {
            self.input_tokens
                .saturating_add(*shape)
                .saturating_add(added)
                > *maximum
        }) {
            return Err(HookError::new(
                HookErrorCategory::InvalidInput,
                "notification does not fit alongside mandatory full input",
            ));
        }
        for (_, shape, occupancy) in &state.limits {
            occupancy.store(
                self.input_tokens
                    .saturating_add(*shape)
                    .saturating_add(added),
                std::sync::atomic::Ordering::Release,
            );
        }
        state.notification_tokens = added;
        state.notifications.push(entry);
        Ok(tokens)
    }

    pub(crate) fn take_notifications(&self) -> Vec<crate::ipc::notify_buffer::PendingNotify> {
        std::mem::take(
            &mut self
                .state
                .lock()
                .expect("request-ready state poisoned")
                .notifications,
        )
    }

    pub(crate) fn validate_notifications(
        &self,
        items: &[session_store::SystemItem],
    ) -> Result<(), HookError> {
        // Validate the final render, including notifications queued concurrently.
        let added = items.iter().fold(0u64, |total, item| {
            total.saturating_add(
                agen::token_counter::item_bytes(&item.to_history_item()).div_ceil(4),
            )
        });
        let state = self.state.lock().expect("request-ready state poisoned");
        if state.limits.iter().any(|(maximum, shape, _)| {
            self.input_tokens
                .saturating_add(*shape)
                .saturating_add(added)
                > *maximum
        }) {
            return Err(HookError::new(
                HookErrorCategory::InvalidInput,
                "final notifications exceed request input limit; mandatory input was not truncated",
            ));
        }
        for (_, shape, occupancy) in &state.limits {
            occupancy.store(
                self.input_tokens
                    .saturating_add(*shape)
                    .saturating_add(added),
                std::sync::atomic::Ordering::Release,
            );
        }
        Ok(())
    }
}

/// Final request hooks can gate a request, but cannot append history directly or yield.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookRequestReadyAction {
    Continue,
    Cancel(String),
}

/// Information passed to `PreToolCall` hooks.
pub struct ToolCallSummary {
    /// Provider-assigned tool call id.
    pub call_id: String,
    /// Registered tool name.
    pub tool_name: String,
    /// Tool arguments as a JSON value (cloned).
    ///
    /// LLM-generated arguments are bounded by max_tokens, so cloning
    /// is cheap relative to tool execution. Structural access is
    /// required for permission decisions (e.g. inspecting a `path`
    /// field), which a stringified preview would not support.
    pub arguments: Value,
}

/// Information passed to `PostToolCall` hooks after the terminal result's
/// annotation/storage callback succeeds. Failure to persist prevents this callback.
pub struct ToolResultSummary {
    /// Provider-assigned tool call id this result corresponds to.
    pub call_id: String,
    /// Registered tool name.
    pub tool_name: String,
    /// Original call arguments, read-only and never an authorization grant.
    pub arguments: Value,
    /// Whether the tool reported an error.
    pub is_error: bool,
    /// Tool output (`summary` always present, `content` may be `None`).
    pub output: ToolOutput,
}

/// Information passed to `OnTurnEnd` hooks.
pub struct TurnEndInfo {
    /// Turn that just ended (0-based).
    pub turn_index: usize,
    /// Tool calls executed in this turn.
    pub tool_calls_count: usize,
    /// Preview of the assistant's final text in this turn.
    /// Truncated at a UTF-8 boundary; empty when no assistant text exists.
    pub final_text_preview: String,
}

// =============================================================================
// Hook Event Kinds
// =============================================================================

/// Marker trait for hook event kinds.
///
/// Each event kind specifies its read-only input and the safe public
/// control-flow action returned by hooks.
pub trait HookEventKind: Send + Sync + 'static {
    /// Read-only input passed to the hook.
    type Input: Send + Sync;
    /// Control-flow action returned by the hook.
    type Output;
}

/// After receiving user input, before adding to history; may continue or cancel.
pub struct OnPromptSubmit;
/// Before each LLM request; may continue, cancel, or yield.
pub struct PreLlmRequest;
/// Before each tool is executed; may continue, deny with a synthetic result,
/// abort, or pause.
pub struct PreToolCall;
/// After ordinary pre-request contributions, before final notification append.
pub struct RequestReady;
/// After each tool completes; observational except it may abort the run.
pub struct PostToolCall;
/// After every terminal assistant response is committed; observational except it may pause.
pub struct OnTurnEnd;

impl HookEventKind for OnPromptSubmit {
    type Input = PromptSubmitInfo;
    type Output = HookPromptAction;
}

impl HookEventKind for PreLlmRequest {
    type Input = PreRequestContext;
    type Output = HookPreRequestAction;
}

impl HookEventKind for RequestReady {
    type Input = RequestReadyContext;
    type Output = HookRequestReadyAction;
}

impl HookEventKind for PreToolCall {
    type Input = ToolCallSummary;
    type Output = HookPreToolAction;
}

impl HookEventKind for PostToolCall {
    type Input = ToolResultSummary;
    type Output = HookPostToolAction;
}

impl HookEventKind for OnTurnEnd {
    type Input = TurnEndInfo;
    type Output = HookTurnEndAction;
}

// =============================================================================
// Hook Trait
// =============================================================================

/// Async hook for a specific event kind.
///
/// Hooks receive a shared reference to the event's read-only input
/// and return a safe public control-flow action. Multiple hooks can be
/// registered per event; they are evaluated in registration order and
/// short-circuit on the first non-continue action.
#[async_trait]
pub trait Hook<E: HookEventKind>: Send + Sync {
    async fn call(&self, input: &E::Input) -> Result<E::Output, HookError>;
}

// =============================================================================
// Hook Registry
// =============================================================================

/// Bounded identity-only view of the committed history visible at a lifecycle
/// boundary. Hook context never carries history payloads; a Feature that needs
/// content must use a separately granted session-exploration service.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HookHistoryRange {
    pub first_entry_ref: Option<SessionEntryRef>,
    pub last_entry_ref: Option<SessionEntryRef>,
    pub entry_count: usize,
}

/// Stable provenance attached to every Worker lifecycle callback.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HookInvocationContext {
    pub workspace_id: Option<String>,
    pub worker_id: String,
    pub session_id: String,

    pub run_id: Option<String>,
    pub turn_index: Option<usize>,
    pub call_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunCommittedExit {
    Finished,
    Paused,
    Yielded,
    Interrupted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunExitContext {
    pub invocation: HookInvocationContext,
    pub exit: RunCommittedExit,
    pub history_len: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RunCommittedContext {
    pub invocation: HookInvocationContext,
    pub exit: RunCommittedExit,
    pub committed_history: HookHistoryRange,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionRewriteKind {
    Rewind,
    Compact,
    Fork,
    Restore,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BeforeSessionRewriteContext {
    pub invocation: HookInvocationContext,
    pub kind: SessionRewriteKind,
    pub current_history: HookHistoryRange,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BeforeSessionRewriteAction {
    Continue,
    Deny(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerStoppingContext {
    pub invocation: HookInvocationContext,
    pub reason: String,
}

/// Context delivered once after a persisted Worker has been restored and all
/// enabled Features have been installed, before the next model-visible turn.
pub struct WorkerRestoredContext {
    pub invocation: HookInvocationContext,
    system_items: RestoreSystemItemAppendHandle,
}

impl WorkerRestoredContext {
    pub(crate) fn new(
        invocation: HookInvocationContext,
        system_items: RestoreSystemItemAppendHandle,
    ) -> Self {
        Self {
            invocation,
            system_items,
        }
    }

    /// Narrow durable append authority for restore-owned typed system items.
    pub fn system_items(&self) -> &RestoreSystemItemAppendHandle {
        &self.system_items
    }
}

pub struct RunExit;
pub struct RunCommitted;
pub struct BeforeSessionRewrite;
pub struct WorkerRestored;
pub struct WorkerStopping;

impl HookEventKind for RunExit {
    type Input = RunExitContext;
    type Output = ();
}

impl HookEventKind for RunCommitted {
    type Input = RunCommittedContext;
    type Output = ();
}

impl HookEventKind for BeforeSessionRewrite {
    type Input = BeforeSessionRewriteContext;
    type Output = BeforeSessionRewriteAction;
}

impl HookEventKind for WorkerRestored {
    type Input = WorkerRestoredContext;
    type Output = ();
}

impl HookEventKind for WorkerStopping {
    type Input = WorkerStoppingContext;
    type Output = ();
}

pub(crate) struct RegisteredHook<E: HookEventKind> {
    owner: String,
    policy: HookExecutionPolicy,
    hook: Box<dyn Hook<E>>,
}

impl<E: HookEventKind> RegisteredHook<E> {
    pub(crate) async fn call(&self, input: &E::Input) -> Result<E::Output, HookExecutionError> {
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(self.policy.timeout_ms),
            self.hook.call(input),
        )
        .await
        .unwrap_or_else(|_| {
            Err(HookError::new(
                HookErrorCategory::Timeout,
                "hook exceeded its host-enforced execution deadline",
            ))
        });
        result.map_err(|source| HookExecutionError {
            owner: self.owner.clone(),
            policy: self.policy.failure,
            source,
        })
    }

    pub(crate) async fn call_optional(
        &self,
        input: &E::Input,
    ) -> Result<Option<E::Output>, HookExecutionError> {
        match self.call(input).await {
            Ok(output) => Ok(Some(output)),
            Err(error) if error.policy == HookFailurePolicy::FailOpenWithDiagnostic => {
                tracing::warn!(owner = %error.owner, error = %error.source, "inline hook failed open");
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("hook `{owner}` failed under {policy:?}: {source}")]
pub struct HookExecutionError {
    pub owner: String,
    pub policy: HookFailurePolicy,
    pub source: HookError,
}

/// Builder for constructing a frozen `HookRegistry`.
#[derive(Default)]
pub struct HookRegistryBuilder {
    on_prompt_submit: Vec<RegisteredHook<OnPromptSubmit>>,
    pre_llm_request: Vec<RegisteredHook<PreLlmRequest>>,
    pub(crate) request_ready: Vec<RegisteredHook<RequestReady>>,
    pre_tool_call: Vec<RegisteredHook<PreToolCall>>,
    post_tool_call: Vec<RegisteredHook<PostToolCall>>,
    on_turn_end: Vec<RegisteredHook<OnTurnEnd>>,
    run_exit: Vec<RegisteredHook<RunExit>>,
    run_committed: Vec<RegisteredHook<RunCommitted>>,
    before_session_rewrite: Vec<RegisteredHook<BeforeSessionRewrite>>,
    worker_restored: Vec<RegisteredHook<WorkerRestored>>,
    worker_stopping: Vec<RegisteredHook<WorkerStopping>>,
}

macro_rules! add_hook_methods {
    ($default:ident, $named:ident, $field:ident, $event:ty) => {
        pub fn $default(&mut self, hook: impl Hook<$event> + 'static) {
            self.$named("worker.host", HookExecutionPolicy::fail_closed(), hook)
                .expect("host hook policy is valid");
        }

        pub fn $named(
            &mut self,
            owner: impl Into<String>,
            policy: HookExecutionPolicy,
            hook: impl Hook<$event> + 'static,
        ) -> Result<(), HookError> {
            let policy = policy.validate()?;
            self.$field.push(RegisteredHook {
                owner: owner.into(),
                policy,
                hook: Box::new(hook),
            });
            Ok(())
        }
    };
}

impl HookRegistryBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    add_hook_methods!(
        add_on_prompt_submit,
        add_named_on_prompt_submit,
        on_prompt_submit,
        OnPromptSubmit
    );
    add_hook_methods!(
        add_pre_llm_request,
        add_named_pre_llm_request,
        pre_llm_request,
        PreLlmRequest
    );
    add_hook_methods!(
        add_pre_tool_call,
        add_named_pre_tool_call,
        pre_tool_call,
        PreToolCall
    );
    add_hook_methods!(
        add_post_tool_call,
        add_named_post_tool_call,
        post_tool_call,
        PostToolCall
    );
    add_hook_methods!(
        add_on_turn_end,
        add_named_on_turn_end,
        on_turn_end,
        OnTurnEnd
    );
    add_hook_methods!(
        add_request_ready,
        add_named_request_ready,
        request_ready,
        RequestReady
    );
    add_hook_methods!(add_run_exit, add_named_run_exit, run_exit, RunExit);
    add_hook_methods!(
        add_run_committed,
        add_named_run_committed,
        run_committed,
        RunCommitted
    );
    add_hook_methods!(
        add_before_session_rewrite,
        add_named_before_session_rewrite,
        before_session_rewrite,
        BeforeSessionRewrite
    );
    add_hook_methods!(
        add_worker_restored,
        add_named_worker_restored,
        worker_restored,
        WorkerRestored
    );
    add_hook_methods!(
        add_worker_stopping,
        add_named_worker_stopping,
        worker_stopping,
        WorkerStopping
    );

    pub(crate) fn checkpoint(&self) -> [usize; 11] {
        [
            self.on_prompt_submit.len(),
            self.pre_llm_request.len(),
            self.pre_tool_call.len(),
            self.post_tool_call.len(),
            self.on_turn_end.len(),
            self.run_exit.len(),
            self.run_committed.len(),
            self.before_session_rewrite.len(),
            self.worker_restored.len(),
            self.worker_stopping.len(),
            self.request_ready.len(),
        ]
    }

    pub(crate) fn rollback_to(&mut self, checkpoint: [usize; 11]) {
        self.on_prompt_submit.truncate(checkpoint[0]);
        self.pre_llm_request.truncate(checkpoint[1]);
        self.pre_tool_call.truncate(checkpoint[2]);
        self.post_tool_call.truncate(checkpoint[3]);
        self.on_turn_end.truncate(checkpoint[4]);
        self.run_exit.truncate(checkpoint[5]);
        self.run_committed.truncate(checkpoint[6]);
        self.before_session_rewrite.truncate(checkpoint[7]);
        self.worker_restored.truncate(checkpoint[8]);
        self.worker_stopping.truncate(checkpoint[9]);
        self.request_ready.truncate(checkpoint[10]);
    }

    pub fn build(self) -> HookRegistry {
        HookRegistry {
            on_prompt_submit: self.on_prompt_submit,
            pre_llm_request: self.pre_llm_request,
            request_ready: self.request_ready,
            pre_tool_call: self.pre_tool_call,
            post_tool_call: self.post_tool_call,
            on_turn_end: self.on_turn_end,
            run_exit: self.run_exit,
            run_committed: self.run_committed,
            before_session_rewrite: self.before_session_rewrite,
            worker_restored: self.worker_restored,
            worker_stopping: self.worker_stopping,
            diagnostics: std::sync::Mutex::new(Vec::new()),
        }
    }
}

/// Frozen registry of hooks. Constructed via [`HookRegistryBuilder::build()`].
pub struct HookRegistry {
    pub(crate) on_prompt_submit: Vec<RegisteredHook<OnPromptSubmit>>,
    pub(crate) pre_llm_request: Vec<RegisteredHook<PreLlmRequest>>,
    pub(crate) request_ready: Vec<RegisteredHook<RequestReady>>,
    pub(crate) pre_tool_call: Vec<RegisteredHook<PreToolCall>>,
    pub(crate) post_tool_call: Vec<RegisteredHook<PostToolCall>>,
    pub(crate) on_turn_end: Vec<RegisteredHook<OnTurnEnd>>,
    run_exit: Vec<RegisteredHook<RunExit>>,
    run_committed: Vec<RegisteredHook<RunCommitted>>,
    before_session_rewrite: Vec<RegisteredHook<BeforeSessionRewrite>>,
    worker_restored: Vec<RegisteredHook<WorkerRestored>>,
    worker_stopping: Vec<RegisteredHook<WorkerStopping>>,
    diagnostics: std::sync::Mutex<Vec<HookExecutionError>>,
}

impl HookRegistry {
    fn record_diagnostic(&self, error: HookExecutionError) {
        let mut diagnostics = self.diagnostics.lock().expect("hook diagnostics poisoned");
        diagnostics.push(error);
        if diagnostics.len() > 128 {
            let remove = diagnostics.len() - 128;
            diagnostics.drain(..remove);
        }
    }

    pub(crate) fn record_chain_timeout(&self, lifecycle: &str) {
        self.record_diagnostic(HookExecutionError {
            owner: format!("worker.{lifecycle}"),
            policy: HookFailurePolicy::AttentionRequired,
            source: HookError::new(
                HookErrorCategory::Timeout,
                "hook chain exceeded its host-enforced lifecycle deadline",
            ),
        });
    }

    pub fn diagnostics(&self) -> Vec<HookExecutionError> {
        self.diagnostics
            .lock()
            .expect("hook diagnostics poisoned")
            .clone()
    }
    pub async fn on_run_exit(&self, context: &RunExitContext) -> Result<(), HookExecutionError> {
        for registration in &self.run_exit {
            if let Err(error) = registration.call(context).await {
                self.record_diagnostic(error.clone());
                match error.policy {
                    HookFailurePolicy::FailOpenWithDiagnostic => {
                        tracing::warn!(owner = %error.owner, error = %error.source, "run-exit hook failed open");
                    }
                    HookFailurePolicy::FailClosed | HookFailurePolicy::AttentionRequired => {
                        return Err(error);
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn on_run_committed(
        &self,
        context: &RunCommittedContext,
    ) -> Result<(), HookExecutionError> {
        for registration in &self.run_committed {
            if let Err(error) = registration.call(context).await {
                self.record_diagnostic(error.clone());
                match error.policy {
                    HookFailurePolicy::FailOpenWithDiagnostic => {
                        tracing::warn!(owner = %error.owner, error = %error.source, "run-committed hook failed open");
                    }
                    HookFailurePolicy::FailClosed | HookFailurePolicy::AttentionRequired => {
                        return Err(error);
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn before_session_rewrite(
        &self,
        context: &BeforeSessionRewriteContext,
    ) -> Result<BeforeSessionRewriteAction, HookExecutionError> {
        let mut denials = Vec::new();
        for registration in &self.before_session_rewrite {
            match registration.call(context).await {
                Ok(BeforeSessionRewriteAction::Continue) => {}
                Ok(BeforeSessionRewriteAction::Deny(reason)) => {
                    denials.push((registration.owner.clone(), reason));
                }
                Err(error) if error.policy == HookFailurePolicy::FailOpenWithDiagnostic => {
                    self.record_diagnostic(error.clone());
                    tracing::warn!(owner = %error.owner, error = %error.source, "session-rewrite hook failed open");
                }
                Err(error) => {
                    self.record_diagnostic(error.clone());
                    return Err(error);
                }
            }
        }
        denials.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(denials
            .into_iter()
            .next()
            .map(|(_, reason)| BeforeSessionRewriteAction::Deny(reason))
            .unwrap_or(BeforeSessionRewriteAction::Continue))
    }

    pub async fn on_worker_restored(
        &self,
        context: &WorkerRestoredContext,
    ) -> Result<(), HookExecutionError> {
        for registration in &self.worker_restored {
            if let Err(error) = registration.call(context).await {
                self.record_diagnostic(error.clone());
                match error.policy {
                    HookFailurePolicy::FailOpenWithDiagnostic => {
                        tracing::warn!(owner = %error.owner, error = %error.source, "worker-restored hook failed open");
                    }
                    HookFailurePolicy::FailClosed | HookFailurePolicy::AttentionRequired => {
                        return Err(error);
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn on_worker_stopping(
        &self,
        context: &WorkerStoppingContext,
    ) -> Result<(), HookExecutionError> {
        let mut failures = Vec::new();
        self.on_worker_stopping_report(context, &mut failures).await;
        failures
            .into_iter()
            .find(|error| error.policy == HookFailurePolicy::FailClosed)
            .map_or(Ok(()), Err)
    }

    /// Run the same policy-governed chain once, retaining even attention/fail-open errors.
    /// Continuing a lifecycle chain is not evidence that its cleanup succeeded. This report
    /// does not infer failures from the bounded, shared diagnostics buffer. The caller owns
    /// collected failures even if its chain deadline cancels the current callback.
    pub(crate) async fn on_worker_stopping_report(
        &self,
        context: &WorkerStoppingContext,
        failures: &mut Vec<HookExecutionError>,
    ) {
        for registration in &self.worker_stopping {
            if let Err(error) = registration.call(context).await {
                self.record_diagnostic(error.clone());
                let fail_closed = error.policy == HookFailurePolicy::FailClosed;
                if !fail_closed {
                    tracing::warn!(owner = %error.owner, error = %error.source, "worker-stopping hook requires attention");
                }
                failures.push(error);
                if fail_closed {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_budget_counts_initial_shape_and_wrapped_notifications_without_double_charging_measurements()
     {
        let prompts = crate::prompt::catalog::PromptCatalog::builtins_only().unwrap();
        let shape = RequestShape::new("system".repeat(100), Default::default());
        let first = RequestReadyContext::new(10, false, Some(shape.clone()), prompts.clone(), true);
        assert!(first.enforce_input_limit(1000).unwrap().input_tokens() >= 160);
        let measured = RequestReadyContext::new(50, true, Some(shape), prompts, true);
        let budget = measured.enforce_input_limit(1000).unwrap();
        assert_eq!(budget.input_tokens(), 50);
        let charged = measured.notify("hello".into()).unwrap();
        assert!(charged > ("hello".len() as u64).div_ceil(4));
        assert_eq!(budget.input_tokens(), 50 + charged);
        let entries = measured.take_notifications();
        let item = crate::ipc::notify_buffer::build_system_item_with_provenance(
            &entries[0],
            &measured.prompts,
            None,
        )
        .unwrap();
        measured
            .validate_notifications(&[item.clone(), item])
            .unwrap();
        assert_eq!(
            budget.input_tokens(),
            50 + charged * 2,
            "pre-tool consumers must see final occupancy, including concurrent notifications"
        );
    }

    #[test]
    fn request_budget_rejects_actual_oversized_wrapper_and_missing_notify_authority() {
        let builtins = crate::prompt::catalog::PromptCatalog::builtins_only().unwrap();
        let source = builtins.projection();
        let mut templates = source.templates.clone();
        templates.insert(
            "internal.notify_wrapper".into(),
            format!("{} {{{{ message }}}}", "wrapper".repeat(100)),
        );
        let projection = crate::prompt::catalog::EffectivePromptCatalog::new(
            templates,
            source.schema_fingerprint.clone(),
            source.toolchain_fingerprint.clone(),
        )
        .unwrap();
        let prompts =
            Arc::new(crate::prompt::catalog::PromptCatalog::from_projection(projection).unwrap());
        let ready = RequestReadyContext::new(10, true, None, prompts.clone(), true);
        ready.enforce_input_limit(100).unwrap();
        assert_eq!(
            ready.notify("tiny".into()).unwrap_err().category,
            HookErrorCategory::InvalidInput
        );
        assert!(ready.take_notifications().is_empty());
        let unavailable = RequestReadyContext::new(10, true, None, prompts, false);
        assert_eq!(
            unavailable.notify("tiny".into()).unwrap_err().category,
            HookErrorCategory::Dependency
        );
    }

    #[test]
    fn system_item_append_handle_queues_only_approved_task_reminder_items() {
        let pending = Arc::new(Mutex::new(Vec::new()));
        let handle = SystemItemAppendHandle::new(Arc::clone(&pending));

        handle.append_task_reminder("remember tasks");

        let queued = pending.lock().expect("pending queue poisoned");
        assert_eq!(queued.len(), 1);
        match &queued[0].item {
            SystemItem::TaskReminder { body, .. } => {
                assert_eq!(body, "remember tasks");
            }
            other => panic!("unexpected system item: {other:?}"),
        }
    }

    #[test]
    fn restore_append_handle_preserves_producer_metadata() {
        let pending = Arc::new(Mutex::new(Vec::new()));
        let handle = RestoreSystemItemAppendHandle::new(Arc::clone(&pending));
        let provenance = session_store::PromptRenderProvenance {
            workspace_id: Some("workspace".into()),

            source_digest: "source".into(),
            projection_digest: "projection".into(),
            logical_name: "internal.resident_memory_restore_section".into(),
        };

        let input = crate::feature::builtin::memory::resident_summary_input(
            "current surface".into(),
            Some(provenance),
        )
        .unwrap();
        let expected = serde_json::to_value(&input).unwrap();
        handle.append_input(input);
        let queued = pending.lock().unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(serde_json::to_value(&queued[0]).unwrap(), expected);
    }

    #[test]
    fn pre_request_context_exposes_handle_only_when_host_supplies_one() {
        let info = PreRequestInfo {
            item_count: 3,
            estimated_tokens: Some(42),
            turn_index: 1,
            tool_calls_this_turn: 2,
        };
        let context = PreRequestContext::new(info, None);

        assert_eq!(context.item_count, 3);
        assert_eq!(context.info().estimated_tokens, Some(42));
        assert!(context.system_items().is_none());
    }

    #[test]
    fn public_pre_tool_hook_actions_cannot_emit_internal_no_result_skip() {
        let continue_action = HookPreToolAction::Continue.into_worker_action("call_1".into());
        assert!(matches!(continue_action, PreToolAction::Continue));

        let deny_action =
            HookPreToolAction::Deny("blocked".into()).into_worker_action("call_2".into());
        match deny_action {
            PreToolAction::SyntheticResult(result) => {
                assert_eq!(result.tool_use_id, "call_2");
                assert_eq!(result.summary, "blocked");
                assert!(result.is_error);
            }
            other => panic!("public deny must produce synthetic result, got {other:?}"),
        }

        let abort_action =
            HookPreToolAction::Abort("stop".into()).into_worker_action("call_3".into());
        assert!(matches!(abort_action, PreToolAction::Abort(reason) if reason == "stop"));

        let pause_action = HookPreToolAction::Pause.into_worker_action("call_4".into());
        assert!(matches!(pause_action, PreToolAction::Pause));
    }

    struct RewriteHook {
        action: BeforeSessionRewriteAction,
    }

    #[async_trait]
    impl Hook<BeforeSessionRewrite> for RewriteHook {
        async fn call(
            &self,
            _input: &BeforeSessionRewriteContext,
        ) -> Result<BeforeSessionRewriteAction, HookError> {
            Ok(self.action.clone())
        }
    }

    struct FailingRewriteHook;

    #[async_trait]
    impl Hook<BeforeSessionRewrite> for FailingRewriteHook {
        async fn call(
            &self,
            _input: &BeforeSessionRewriteContext,
        ) -> Result<BeforeSessionRewriteAction, HookError> {
            Err(HookError::new(
                HookErrorCategory::Dependency,
                "provider unavailable",
            ))
        }
    }

    fn rewrite_context() -> BeforeSessionRewriteContext {
        BeforeSessionRewriteContext {
            invocation: HookInvocationContext {
                workspace_id: Some("workspace".into()),
                worker_id: "worker".into(),
                session_id: "session".into(),

                run_id: None,
                turn_index: None,
                call_id: None,
            },
            kind: SessionRewriteKind::Compact,
            current_history: HookHistoryRange::default(),
        }
    }

    #[tokio::test]
    async fn rewrite_denials_are_resolved_by_owner_not_registration_order() {
        let mut builder = HookRegistryBuilder::new();
        builder
            .add_named_before_session_rewrite(
                "z-feature",
                HookExecutionPolicy::fail_closed(),
                RewriteHook {
                    action: BeforeSessionRewriteAction::Deny("z denied".into()),
                },
            )
            .unwrap();
        builder
            .add_named_before_session_rewrite(
                "a-feature",
                HookExecutionPolicy::fail_closed(),
                RewriteHook {
                    action: BeforeSessionRewriteAction::Deny("a denied".into()),
                },
            )
            .unwrap();

        assert_eq!(
            builder
                .build()
                .before_session_rewrite(&rewrite_context())
                .await
                .unwrap(),
            BeforeSessionRewriteAction::Deny("a denied".into())
        );
    }

    #[tokio::test]
    async fn hook_failure_policy_is_applied_at_the_registry_boundary() {
        let mut fail_open = HookRegistryBuilder::new();
        fail_open
            .add_named_before_session_rewrite(
                "feature",
                HookExecutionPolicy::new(HookFailurePolicy::FailOpenWithDiagnostic, 30_000),
                FailingRewriteHook,
            )
            .unwrap();
        let fail_open = fail_open.build();
        assert_eq!(
            fail_open
                .before_session_rewrite(&rewrite_context())
                .await
                .unwrap(),
            BeforeSessionRewriteAction::Continue
        );
        assert_eq!(fail_open.diagnostics().len(), 1);

        let mut fail_closed = HookRegistryBuilder::new();
        fail_closed
            .add_named_before_session_rewrite(
                "feature",
                HookExecutionPolicy::fail_closed(),
                FailingRewriteHook,
            )
            .unwrap();
        let error = fail_closed
            .build()
            .before_session_rewrite(&rewrite_context())
            .await
            .unwrap_err();
        assert_eq!(error.source.category, HookErrorCategory::Dependency);
    }

    struct NeverReturns;

    #[async_trait]
    impl Hook<BeforeSessionRewrite> for NeverReturns {
        async fn call(
            &self,
            _input: &BeforeSessionRewriteContext,
        ) -> Result<BeforeSessionRewriteAction, HookError> {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn hook_execution_deadline_cancels_a_non_cooperative_callback() {
        let mut builder = HookRegistryBuilder::new();
        builder
            .add_named_before_session_rewrite(
                "feature",
                HookExecutionPolicy::new(HookFailurePolicy::FailClosed, 10),
                NeverReturns,
            )
            .unwrap();
        let registry = builder.build();

        let error = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            registry.before_session_rewrite(&rewrite_context()),
        )
        .await
        .expect("host hook deadline must terminate the callback")
        .unwrap_err();
        assert_eq!(error.source.category, HookErrorCategory::Timeout);
        assert_eq!(registry.diagnostics().len(), 1);
    }

    #[test]
    fn invalid_hook_execution_budget_is_rejected_before_registration() {
        let mut builder = HookRegistryBuilder::new();
        let error = builder
            .add_named_before_session_rewrite(
                "feature",
                HookExecutionPolicy::new(HookFailurePolicy::FailClosed, 0),
                NeverReturns,
            )
            .unwrap_err();
        assert_eq!(error.category, HookErrorCategory::InvalidInput);
    }

    #[derive(Clone)]
    struct FailingStoppingHook {
        calls: Arc<Mutex<Vec<&'static str>>>,
        name: &'static str,
        entered: Option<Arc<tokio::sync::Notify>>,
    }

    #[async_trait]
    impl Hook<WorkerStopping> for FailingStoppingHook {
        async fn call(&self, _: &WorkerStoppingContext) -> Result<(), HookError> {
            self.calls.lock().unwrap().push(self.name);
            if let Some(entered) = &self.entered {
                entered.notify_one();
                return std::future::pending().await;
            }
            Err(HookError::new(HookErrorCategory::Dependency, self.name))
        }
    }

    fn stopping_context() -> WorkerStoppingContext {
        WorkerStoppingContext {
            invocation: rewrite_context().invocation,
            reason: "owned shutdown".into(),
        }
    }

    #[tokio::test]
    async fn stopping_report_retains_all_policies_once_and_preserves_fail_closed_order() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut builder = HookRegistryBuilder::new();
        for (name, failure) in [
            ("attention", HookFailurePolicy::AttentionRequired),
            ("open", HookFailurePolicy::FailOpenWithDiagnostic),
            ("closed", HookFailurePolicy::FailClosed),
            ("unreached", HookFailurePolicy::AttentionRequired),
        ] {
            builder
                .add_named_worker_stopping(
                    name,
                    HookExecutionPolicy::new(failure, 1_000),
                    FailingStoppingHook {
                        calls: calls.clone(),
                        name,
                        entered: None,
                    },
                )
                .unwrap();
        }
        let registry = builder.build();
        let mut failures = Vec::new();
        registry
            .on_worker_stopping_report(&stopping_context(), &mut failures)
            .await;
        assert_eq!(*calls.lock().unwrap(), ["attention", "open", "closed"]);
        assert_eq!(
            failures
                .iter()
                .map(|error| error.source.diagnostic.as_str())
                .collect::<Vec<_>>(),
            ["attention", "open", "closed"]
        );
        assert!(
            failures
                .iter()
                .all(|error| error.source.category == HookErrorCategory::Dependency)
        );
        assert_eq!(registry.diagnostics().len(), 3);
    }

    #[tokio::test]
    async fn stopping_compatibility_result_keeps_fail_open_policy_without_repeating_callback() {
        for failure in [
            HookFailurePolicy::AttentionRequired,
            HookFailurePolicy::FailOpenWithDiagnostic,
            HookFailurePolicy::FailClosed,
        ] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let mut builder = HookRegistryBuilder::new();
            builder
                .add_named_worker_stopping(
                    "stop",
                    HookExecutionPolicy::new(failure, 1_000),
                    FailingStoppingHook {
                        calls: calls.clone(),
                        name: "stop",
                        entered: None,
                    },
                )
                .unwrap();
            let registry = builder.build();
            let result = registry.on_worker_stopping(&stopping_context()).await;
            assert_eq!(result.is_err(), failure == HookFailurePolicy::FailClosed);
            assert_eq!(*calls.lock().unwrap(), ["stop"]);
            assert_eq!(registry.diagnostics().len(), 1);
        }
    }

    #[tokio::test]
    async fn cancelling_stopping_chain_preserves_failures_already_collected_by_owner() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let entered = Arc::new(tokio::sync::Notify::new());
        let mut builder = HookRegistryBuilder::new();
        for (name, pending) in [("completed-failure", false), ("in-flight", true)] {
            builder
                .add_named_worker_stopping(
                    name,
                    HookExecutionPolicy::new(HookFailurePolicy::AttentionRequired, 1_000),
                    FailingStoppingHook {
                        calls: calls.clone(),
                        name,
                        entered: pending.then(|| entered.clone()),
                    },
                )
                .unwrap();
        }
        let registry = builder.build();
        let context = stopping_context();
        let mut failures = Vec::new();
        {
            let chain = registry.on_worker_stopping_report(&context, &mut failures);
            tokio::pin!(chain);
            tokio::select! {
                _ = &mut chain => panic!("second callback must remain in flight"),
                _ = entered.notified() => {},
            }
        }
        assert_eq!(*calls.lock().unwrap(), ["completed-failure", "in-flight"]);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].source.diagnostic, "completed-failure");
    }

    #[test]
    fn hook_diagnostics_are_utf8_bounded() {
        let error = HookError::new(HookErrorCategory::Internal, "界".repeat(1_000));
        assert!(error.diagnostic.len() <= HOOK_DIAGNOSTIC_MAX_BYTES);
        assert!(error.diagnostic.is_char_boundary(error.diagnostic.len()));
    }
}
