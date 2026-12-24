//! Provider-independent orchestration of turns and tool execution.
//!
//! The Engine uses common Request and Event types to keep wire formats and
//! authentication out of the turn loop. It delegates caller control decisions to
//! Interceptor and does not own notification intake, storage, or segment switches
//! during compaction.
//!
//! New history items enter in-memory history only after their annotation callback
//! succeeds. Hosts that require persistence record items in that callback.
//! Request-time reordering and pruning operate on a clone, preserving stored order
//! and caller-owned annotations.
//!
//! Retries before a stream opens differ from continuation requests after partial
//! output has been recorded. A stream failure after early tool dispatch disables
//! automatic continuation: regenerating the same side effect under a new call ID
//! is unsafe, so the Engine finalizes the executions it owns and returns an error.

use std::collections::{HashMap, HashSet, VecDeque};
use std::{future::Future, marker::PhantomData, pin::Pin, sync::Arc, time::Instant};

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::Instant as TokioInstant;
use tracing::{debug, info, trace, warn};

use crate::{
    History, HistoryEntry, Item,
    callback::{
        ClosureMetaHandler, ClosureTextBlockHandler, ClosureThinkingBlockHandler,
        ClosureToolUseBlockHandler, TextBlockScope, ThinkingBlockScope, ToolUseBlockScope,
    },
    handler::{ErrorKind, StatusKind, ToolUseBlockStart, UsageKind},
    interceptor::{
        AssistantTurnEndContext, DefaultInterceptor, Interceptor, InterceptorCallId,
        InterceptorCounter, InterceptorCounters, InterceptorError, InterceptorErrorCategory,
        InterceptorFailure, InterceptorInvocation, InterceptorPhase, InterceptorRunId,
        InterceptorTurnId, PendingHistoryAppendsContext, PostToolAction, PreLlmRequestContext,
        PreRequestAction, PreToolAction, PromptAction, PromptSubmitContext, RunExitContext,
        ToolCallInfo, ToolResultInfo, TurnEndAction,
    },
    llm_client::{
        ClientError, ConfigWarning, ItemStatus, LlmClient, Request, RequestConfig, ResponseStream,
        ToolDefinition, error::is_retryable, event::Event, retry::RetryPolicy,
        transport::DEFAULT_FIRST_STREAM_EVENT_TIMEOUT,
    },
    state::{EngineState, Locked, Mutable},
    timeline::event::{ErrorEvent, StatusEvent, UsageEvent},
    timeline::{TextBlockCollector, ThinkingBlockCollector, Timeline, ToolCallCollector},
    tool::{
        ToolCall, ToolDefinition as EngineToolDefinition, ToolError, ToolExecutionContext,
        ToolExecutionHandle, ToolExecutionPolicy, ToolExecutionTerminal, ToolOutputLimits,
        ToolResult, ToolResultDisposition, truncate_content,
    },
    tool_server::{ToolServer, ToolServerHandle},
};

/// Engine errors
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// Client error
    #[error("Client error: {0}")]
    Client(#[from] ClientError),
    /// Tool error
    #[error("Tool error: {0}")]
    Tool(#[from] ToolError),
    /// Execution was aborted
    #[error("Aborted: {0}")]
    Aborted(String),
    /// Cancelled by CancellationToken
    #[error("Cancelled")]
    Cancelled,
    /// Paused by the caller at the next safe boundary.
    #[error("Paused")]
    PauseRequested,
    /// Config warnings (unsupported options)
    #[error("Config warnings: {}", .0.iter().map(|w| w.to_string()).collect::<Vec<_>>().join(", "))]
    ConfigWarnings(Vec<ConfigWarning>),
    /// A durable-history observer rejected an item before it entered history.
    #[error("History append failed: {0}")]
    HistoryAppend(String),
    /// A trusted host interceptor callback failed.
    #[error(transparent)]
    Interceptor(#[from] InterceptorFailure),
    /// Tool terminalization lost its execution-attempt compare-and-set fence.
    #[error("Tool execution attempt fence failed: {0}")]
    ToolAttemptFence(String),
}

/// Policy completion is not permission to start work when an interruption was
/// queued during its final poll. Cancel wins when both requests are observed.
fn check_policy_interruption(
    cancel_rx: &mut mpsc::Receiver<()>,
    pause_rx: &mut mpsc::Receiver<()>,
) -> Result<(), EngineError> {
    if cancel_rx.try_recv().is_ok() {
        return Err(EngineError::Cancelled);
    }
    if pause_rx.try_recv().is_ok() {
        return Err(EngineError::PauseRequested);
    }
    Ok(())
}

/// Poll one policy invocation, never a second copy of its side effects. Dropping
/// a pending policy stops admission, not any already-owned tool execution; the
/// caller must drain that execution through its original attempt fence.
async fn await_tool_policy<T>(
    policy: impl Future<Output = Result<T, InterceptorError>>,
    phase: InterceptorPhase,
    cancel_rx: &mut mpsc::Receiver<()>,
    pause_rx: &mut mpsc::Receiver<()>,
) -> Result<T, EngineError> {
    let result = tokio::select! {
        biased;
        Some(()) = cancel_rx.recv() => return Err(EngineError::Cancelled),
        Some(()) = pause_rx.recv() => return Err(EngineError::PauseRequested),
        result = policy => result,
    };
    check_policy_interruption(cancel_rx, pause_rx)?;
    result.map_err(|error| InterceptorFailure::new(phase, error).into())
}

/// A consumed Pause still bounds post-policy processing while owned tools drain.
/// Terminal history and publication happen before this wait, so expiring it
/// cannot discard the result or reopen the execution attempt.
#[derive(Clone, Copy)]
enum PostToolPolicyWait {
    Skip,
    Interruptible,
    UntilPauseSafeBoundary(TokioInstant),
}

impl PostToolPolicyWait {
    fn for_pause_deadline(deadline: Option<TokioInstant>) -> Self {
        deadline.map_or(Self::Interruptible, Self::UntilPauseSafeBoundary)
    }

    fn pause_deadline(self) -> Option<TokioInstant> {
        match self {
            Self::UntilPauseSafeBoundary(deadline) => Some(deadline),
            _ => None,
        }
    }
}

/// Tool registration error
#[derive(Debug, thiserror::Error)]
pub enum ToolRegistryError {
    /// A tool with the same name is already registered
    #[error("Tool with name '{0}' already registered")]
    DuplicateName(String),
}

/// When provider-confirmed tool calls may begin execution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ToolCallDispatchMode {
    /// Wait for the complete assistant response before starting any tools.
    AfterResponse,
    /// Start calls at trustworthy provider per-call completion boundaries.
    #[default]
    OnToolCallComplete,
}

/// Engine configuration
#[derive(Debug, Clone, Default)]
pub struct EngineConfig {
    pub tool_call_dispatch: ToolCallDispatchMode,
}

/// Project terminal tool outputs into the assistant's original ToolCall order.
///
/// Runtime history intentionally retains completion order so every result can
/// be committed without waiting for slower siblings. An internal durable
/// response boundary lets this projection move every early result after the
/// complete assistant response, even when trailing text/reasoning arrived after
/// a fast result. Boundaries are never exposed to providers.
struct ProviderHistoryProjection {
    items: Vec<Item>,
    original_to_projected_index: Vec<usize>,
}

fn normalize_tool_run(run: &mut [(usize, Item)], call_order: &HashMap<String, usize>) {
    run.sort_by_key(|(_, item)| match item {
        Item::ToolCall {
            call_id,
            call_index,
            ..
        } => (
            0usize,
            call_index
                .or_else(|| call_order.get(call_id).copied())
                .unwrap_or(usize::MAX),
        ),
        Item::ToolResult { call_id, .. } => (
            1usize,
            call_order.get(call_id).copied().unwrap_or(usize::MAX),
        ),
        _ => unreachable!("tool run contains only calls and results"),
    });
}

fn normalize_legacy_history(
    materialized: &mut [(usize, Item)],
    call_order: &HashMap<String, usize>,
) {
    let mut index = 0usize;
    while index < materialized.len() {
        if !matches!(
            materialized[index].1,
            Item::ToolCall { .. } | Item::ToolResult { .. }
        ) {
            index += 1;
            continue;
        }
        let start = index;
        while index < materialized.len()
            && matches!(
                materialized[index].1,
                Item::ToolCall { .. } | Item::ToolResult { .. }
            )
        {
            index += 1;
        }
        normalize_tool_run(&mut materialized[start..index], call_order);
    }
}

fn normalize_response_history(response: &mut [(usize, Item)], call_order: &HashMap<String, usize>) {
    // Provider-confirmed call completions can be observed out of index order.
    // Reorder only the values occupying ToolCall slots so surrounding assistant
    // text/reasoning retains its streamed order.
    let mut calls = response
        .iter()
        .filter_map(|(_, item)| match item {
            Item::ToolCall { .. } => Some(item.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    calls.sort_by_key(|item| match item {
        Item::ToolCall {
            call_id,
            call_index,
            ..
        } => call_index
            .or_else(|| call_order.get(call_id).copied())
            .unwrap_or(usize::MAX),
        _ => unreachable!("filtered ToolCall list"),
    });
    let mut calls = calls.into_iter();
    for (_, item) in response.iter_mut() {
        if matches!(item, Item::ToolCall { .. }) {
            *item = calls.next().expect("one replacement per ToolCall slot");
        }
    }

    // A host-injected user/system item is a hard provider turn boundary. Do not
    // move a result across it; normalize each assistant-side region separately.
    let mut start = 0usize;
    for index in 0..=response.len() {
        let at_boundary = index == response.len()
            || matches!(
                response[index].1,
                Item::Message {
                    role: crate::llm_client::types::Role::User
                        | crate::llm_client::types::Role::System,
                    ..
                }
            );
        if at_boundary {
            response[start..index].sort_by_key(|(_, item)| match item {
                Item::ToolResult { call_id, .. } => (
                    1usize,
                    call_order.get(call_id).copied().unwrap_or(usize::MAX),
                ),
                _ => (0usize, 0usize),
            });
            start = index.saturating_add(1);
        }
    }
}

fn materialize_provider_history(items: &[Item]) -> ProviderHistoryProjection {
    let mut call_order = HashMap::<String, usize>::new();
    let mut next_call_order = 0usize;
    for item in items {
        if let Item::ToolCall {
            call_id,
            call_index,
            ..
        } = item
        {
            call_order.insert(call_id.clone(), call_index.unwrap_or(next_call_order));
            next_call_order += 1;
        }
    }

    let first_boundary = items
        .iter()
        .position(|item| matches!(item, Item::AssistantResponseBoundary { .. }));
    let legacy_end = first_boundary.unwrap_or(items.len());
    let mut legacy = items[..legacy_end]
        .iter()
        .cloned()
        .enumerate()
        .collect::<Vec<_>>();
    normalize_legacy_history(&mut legacy, &call_order);

    let mut materialized = legacy;
    let mut boundary_indices = Vec::new();
    let mut index = legacy_end;
    while index < items.len() {
        debug_assert!(matches!(
            items[index],
            Item::AssistantResponseBoundary { .. }
        ));
        boundary_indices.push(index);
        let start = index + 1;
        let end = items[start..]
            .iter()
            .position(|item| matches!(item, Item::AssistantResponseBoundary { .. }))
            .map(|offset| start + offset)
            .unwrap_or(items.len());
        let mut response = items[start..end]
            .iter()
            .cloned()
            .enumerate()
            .map(|(offset, item)| (start + offset, item))
            .collect::<Vec<_>>();
        normalize_response_history(&mut response, &call_order);
        materialized.extend(response);
        index = end;
    }

    let mut original_to_projected_index = vec![0; items.len()];
    for (projected_index, (original_index, _)) in materialized.iter().enumerate() {
        original_to_projected_index[*original_index] = projected_index;
    }
    for boundary_index in boundary_indices {
        let preceding_projected = materialized
            .iter()
            .take_while(|(original_index, _)| *original_index < boundary_index)
            .count()
            .saturating_sub(1);
        original_to_projected_index[boundary_index] = preceding_projected;
    }

    ProviderHistoryProjection {
        items: materialized.into_iter().map(|(_, item)| item).collect(),
        original_to_projected_index,
    }
}

/// Legacy serializable outcome used by the Worker session-log compatibility boundary.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EngineResult {
    Finished,
    Paused,
    LimitReached,
    Yielded,
}

/// The public termination boundary for one logical engine run.
#[derive(Debug)]
pub enum EngineRunExit {
    Finished,
    Paused,
    Yielded,
    Interrupted(RunInterruptionReason),
}

/// A typed reason why an engine run could not finish normally.
#[derive(Debug)]
pub enum RunInterruptionReason {
    LimitReached,
    ContextWindowExceeded,
    Cancelled,
    Unexpected(EngineError),
}

impl From<Result<EngineResult, EngineError>> for EngineRunExit {
    fn from(result: Result<EngineResult, EngineError>) -> Self {
        match result {
            Ok(EngineResult::Finished) => Self::Finished,
            Ok(EngineResult::Paused) => Self::Paused,
            Ok(EngineResult::Yielded) => Self::Yielded,
            Ok(EngineResult::LimitReached) => {
                Self::Interrupted(RunInterruptionReason::LimitReached)
            }
            Err(EngineError::Client(ClientError::ContextWindowExceeded)) => {
                Self::Interrupted(RunInterruptionReason::ContextWindowExceeded)
            }
            Err(EngineError::Cancelled) => Self::Interrupted(RunInterruptionReason::Cancelled),
            Err(EngineError::PauseRequested) => Self::Paused,
            Err(error) => Self::Interrupted(RunInterruptionReason::Unexpected(error)),
        }
    }
}

/// Result of [`Engine::run`] or [`Engine::resume`].
///
/// Contains the `Locked` Engine (ready for subsequent runs) and the outcome.
pub struct EngineRunOutput<C: LlmClient, A: Send + Sync = ()> {
    /// The Engine, now in Locked state.
    pub engine: Engine<C, Locked, A>,
    /// Outcome of the turn.
    pub result: EngineRunExit,
}

/// Internal: tool execution result
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolExecutionResult {
    Completed,
    Paused,
}

#[derive(Debug, Clone)]
struct ToolExecutionAttempt {
    attempt_id: String,
    terminal: bool,
}

type ToolTerminalTask = Pin<Box<dyn Future<Output = (String, ToolResult)> + Send>>;
type ToolCallExecutionInfo = (
    ToolCall,
    crate::tool::ToolMeta,
    Arc<dyn crate::tool::Tool>,
    ToolExecutionContext,
);

/// One response-scoped execution batch whose calls are admitted as their
/// provider-confirmed blocks complete.
struct EarlyToolExecutionBatch {
    batch_id: String,
    turn_id: usize,
    calls: Vec<(usize, ToolCall)>,
    seen_call_ids: HashSet<String>,
    call_info_map: HashMap<String, ToolCallExecutionInfo>,
    started_calls: Vec<(String, String)>,
    attempt_fence: ToolExecutionAttemptFence,
    futures: FuturesUnordered<ToolTerminalTask>,
    execution_handles: HashMap<String, ToolExecutionHandle>,
    synthetic_results: VecDeque<ToolResult>,
    terminal_call_ids: HashSet<String>,
    dispatched_any: bool,
}

impl EarlyToolExecutionBatch {
    fn new(batch_id: String, turn_id: usize) -> Self {
        Self {
            batch_id,
            turn_id,
            calls: Vec::new(),
            seen_call_ids: HashSet::new(),
            call_info_map: HashMap::new(),
            started_calls: Vec::new(),
            attempt_fence: ToolExecutionAttemptFence::default(),
            futures: FuturesUnordered::new(),
            execution_handles: HashMap::new(),
            synthetic_results: VecDeque::new(),
            terminal_call_ids: HashSet::new(),
            dispatched_any: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EarlyToolAdmission {
    Continue,
    Pause,
}

/// Per-batch compare-and-set fence for terminal ToolResult commits.
///
/// A completion may commit only when its attempt id still matches the active
/// execution for that call and no prior terminal output has won the fence.
#[derive(Debug, Default)]
struct ToolExecutionAttemptFence {
    attempts: HashMap<String, ToolExecutionAttempt>,
}

impl ToolExecutionAttemptFence {
    fn register(&mut self, call_id: String, attempt_id: String) {
        self.attempts.insert(
            call_id,
            ToolExecutionAttempt {
                attempt_id,
                terminal: false,
            },
        );
    }

    fn can_commit(&self, call_id: &str, attempt_id: &str) -> bool {
        matches!(
            self.attempts.get(call_id),
            Some(attempt) if attempt.attempt_id == attempt_id && !attempt.terminal
        )
    }

    fn commit_terminal(&mut self, call_id: &str, attempt_id: &str) -> bool {
        let Some(attempt) = self.attempts.get_mut(call_id) else {
            return false;
        };
        if attempt.attempt_id != attempt_id || attempt.terminal {
            return false;
        }
        attempt.terminal = true;
        true
    }

    fn is_terminal(&self, call_id: &str) -> bool {
        self.attempts
            .get(call_id)
            .is_some_and(|attempt| attempt.terminal)
    }

    #[cfg(test)]
    fn attempt_id(&self, call_id: &str) -> Option<&str> {
        self.attempts
            .get(call_id)
            .map(|attempt| attempt.attempt_id.as_str())
    }
}

const MAX_STREAM_CONTINUATIONS: u32 = 3;

// Shared by HTTP opens, streamed overloads and continuations of one response.
// A successful stream open alone must not reset the transient failure budget.
#[derive(Default)]
struct StreamRetryState {
    started: Option<Instant>,
    failed_attempts: u32,
}

/// Central component for managing LLM interactions
///
/// Receives input from the user, sends requests to the LLM, and
/// automatically executes tool calls if any, advancing the turn.
///
/// # State Transitions (Type-state)
///
/// - [`Mutable`]: Initial state. System prompt and tools can be edited; history is caller-owned.
/// - [`Locked`]: Cache-protected state. Prefix context is immutable; only `run()` / `resume()` are available.
///
/// Calling `run()` on a `Mutable` Engine consumes it and returns a
/// `Locked` Engine together with the result. The engine borrows the caller's
/// [`History`] only while running, so host annotations stay with
/// the host-owned history and are never projected to providers.
///
/// ```ignore
/// let mut history = History::new();
/// let mut engine = Engine::new(client)
///     .system_prompt("You are a helpful assistant.");
/// engine.register_tool(my_tool);
///
/// // Mutable::run() consumes self → EngineRunOutput { engine: Locked, result }
/// let out = engine.run(&mut history, "Hello").await?;
/// let mut engine = out.engine;
///
/// // Locked::run() borrows &mut self
/// engine.run(&mut history, "Follow-up").await?;
///
/// // To edit between turns, unlock back to Mutable
/// let mut engine = engine.unlock();
/// history.truncate(5);
/// let out = engine.run(&mut history, "Continue").await?;
/// let mut engine = out.engine;
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmRetryNotice {
    /// Number of the most recently failed attempt, starting at 1.
    pub failed_attempt: u32,
    pub max_attempts: u32,
    pub wait: std::time::Duration,
    pub elapsed: std::time::Duration,
    pub status: Option<u16>,
    pub error: String,
}

#[derive(Debug)]
enum StreamCompletion {
    Complete,
    Interrupted { reason: String },
}

struct StreamResponseOutput {
    completion: StreamCompletion,
    early_tools: Option<EarlyToolExecutionBatch>,
}

const RESPONSE_STREAM_PUMP_CAPACITY: usize = 64;

struct ResponseStreamPump {
    receiver: mpsc::Receiver<Result<Event, ClientError>>,
    task: tokio::task::JoinHandle<()>,
}

impl ResponseStreamPump {
    fn start(mut stream: ResponseStream) -> Self {
        let (sender, receiver) = mpsc::channel(RESPONSE_STREAM_PUMP_CAPACITY);
        let task = tokio::spawn(async move {
            while let Some(event) = stream.next().await {
                if sender.send(event).await.is_err() {
                    break;
                }
            }
        });
        Self { receiver, task }
    }

    async fn recv(&mut self) -> Option<Result<Event, ClientError>> {
        self.receiver.recv().await
    }
}

impl Drop for ResponseStreamPump {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Coordinates LLM responses, tool results, and control callbacks in one turn loop.
///
/// History belongs to the caller. `run` appends new input and starts a logical run;
/// `resume` continues a paused or yielded run without creating a new user message.
/// The turn budget survives pauses and yields, so resuming does not reset the limit.
///
/// Type states restrict Engine configuration changes; they do not guarantee that
/// external History remains unchanged or that the provider reports a cache hit.
pub struct Engine<C: LlmClient, S: EngineState = Mutable, A: Send + Sync = ()> {
    /// LLM client
    client: C,
    /// Retry policy for opening an LLM response stream.
    retry_policy: RetryPolicy,
    /// Event timeline
    timeline: Timeline,
    /// Text block collector (Timeline handler)
    text_block_collector: TextBlockCollector,
    /// Tool call collector (Timeline handler)
    tool_call_collector: ToolCallCollector,
    /// Thinking block collector (Timeline handler). Buffers completed blocks and
    /// their metadata for one turn before appending them to history.
    thinking_block_collector: ThinkingBlockCollector,
    /// Tool server handle
    tool_server: ToolServerHandle,
    /// Interceptor for control-flow decisions
    interceptor: Box<dyn Interceptor<A>>,
    /// System prompt
    system_prompt: Option<String>,
    /// History length at lock time (only meaningful in Locked state)
    locked_prefix_len: usize,
    /// Cumulative AgentTurns started during this Engine's lifetime.
    ///
    /// The logical run's turn budget is tracked separately in `active_run_turn_count`.
    turn_count: usize,
    /// AgentTurns consumed by the currently active logical run.
    ///
    /// A fresh [`run`](Self::run) starts at zero. Pause and Yield retain the
    /// count for [`resume`](Self::resume), while terminal outcomes clear it.
    /// `max_turns` is enforced against this run-scoped count rather than the
    /// cumulative `turn_count` above.
    active_run_turn_count: Option<usize>,
    /// Identity retained across pause/yield and resume.
    active_run_id: Option<InterceptorRunId>,
    next_run_id: u64,
    interceptor_invocation_count: usize,
    last_run_exit_observer_failure: Option<InterceptorFailure>,
    /// LlmCall count (per-Engine running counter, monotonic). Unlike
    /// `turn_count` this never collapses retries.
    llm_call_count: usize,
    /// Tool execution batch count (per-Engine running counter, monotonic).
    /// Each batch corresponds to one collected assistant tool-call set or one
    /// resumed pending tool-call set.
    tool_execution_batch_count: usize,
    /// Maximum number of AgentTurns (None = unlimited)
    max_turns: Option<u32>,
    /// Selected tool-call execution start boundary.
    tool_call_dispatch_mode: ToolCallDispatchMode,
    /// Dispatch configuration the early-dispatch deferral warning was last
    /// emitted for, as `(mode, provider_supports_early,
    /// interceptor_supports_early)`. The warning describes the loaded
    /// client rather than an individual request, so it fires once per
    /// distinct configuration and again after `replace_client` loads a
    /// new client.
    early_dispatch_deferred_warned_for: Option<(ToolCallDispatchMode, bool, bool)>,
    /// Caller-selected policy for interrupting started provider operations.
    tool_execution_policy: ToolExecutionPolicy,
    /// AgentTurn-start callbacks (1:1 with LlmCall today)
    turn_start_cbs: Vec<Box<dyn Fn(usize) + Send + Sync>>,
    /// AgentTurn-end callbacks (1:1 with LlmCall today)
    turn_end_cbs: Vec<Box<dyn Fn(usize) + Send + Sync>>,
    /// LlmCall-start callbacks (per individual LLM generation request,
    /// retries included once retry lands)
    llm_call_start_cbs: Vec<Box<dyn Fn(usize) + Send + Sync>>,
    /// LlmCall-end callbacks
    llm_call_end_cbs: Vec<Box<dyn Fn(usize) + Send + Sync>>,
    /// Transport-level retry callbacks for a specific LlmCall.
    llm_retry_cbs: Vec<Box<dyn Fn(usize, &LlmRetryNotice) + Send + Sync>>,
    /// Stream continuation callbacks for a specific LlmCall.
    llm_continuation_cbs: Vec<Box<dyn Fn(usize, u32, u32, &str) + Send + Sync>>,
    /// Stream event callbacks. Fired for every normalized provider stream
    /// event before it enters the Timeline.
    stream_event_cbs: Vec<Box<dyn Fn(usize, usize, &Event) + Send + Sync>>,
    /// Pre-stream lifecycle callbacks for debugging stalls before provider
    /// stream events become visible.
    lifecycle_trace_cbs: Vec<Arc<dyn Fn(usize, usize, &str, &Value) + Send + Sync>>,
    /// Non-fatal warning callbacks. Invoked when the Engine wants to
    /// surface an advisory message to the caller so it can be forwarded
    /// to the user — distinct from `tracing::warn!`, which is for
    /// developer-facing logs.
    warning_cbs: Vec<Box<dyn Fn(&str) + Send + Sync>>,
    /// Tool-result callbacks. Invoked once per completed tool call
    /// after post-execution interceptors and the output byte-cap
    /// truncation have been applied — i.e. on the same data that
    /// enters history.
    tool_result_cbs: Vec<Box<dyn Fn(&ToolResult) + Send + Sync>>,
    /// History-append callbacks. Invoked before non-streamed items enter
    /// engine history. An error rejects the item and aborts the turn, allowing
    /// upper layers to make durable storage the commit gate.
    history_append_cbs: Vec<Box<dyn Fn(&Item) -> Result<(), String> + Send + Sync>>,
    /// Durable host commit gate for image-result corrections. Runs before the
    /// correction becomes live or a replacement request can be sent.
    image_rejection_handler:
        Option<Box<dyn Fn(&HistoryEntry<A>, &Item) -> Result<(), String> + Send + Sync>>,
    /// Request configuration (max_tokens, temperature, etc.)
    request_config: RequestConfig,
    /// Cancel notification channel (for interrupting execution)
    cancel_tx: mpsc::Sender<()>,
    cancel_rx: mpsc::Receiver<()>,
    /// Pause notification channel. Unlike cancellation, this waits for already
    /// started tools to reach provider-confirmed terminal results.
    pause_tx: mpsc::Sender<()>,
    pause_rx: mpsc::Receiver<()>,
    /// Byte-size caps applied to tool `content` before it reaches history.
    /// `None` disables truncation (tests and minimal setups).
    tool_output_limits: Option<ToolOutputLimits>,
    /// Prune configuration. `None` disables the prune projection.
    prune_config: Option<crate::prune::PruneConfig>,
    /// Callback that estimates prefix token counts, injected by higher
    /// layers that own usage measurements. `None` disables the prune
    /// projection.
    token_estimator: Option<crate::prune::TokenEstimator>,
    /// Callback that estimates token savings for a drop range, injected
    /// by higher layers that own usage measurements. `None` disables
    /// the prune projection.
    savings_estimator: Option<crate::prune::SavingsEstimator>,
    /// Optional observer fired once per prune evaluation (regardless of
    /// whether projection actually fired). `None` disables instrumentation.
    prune_observer: Option<crate::prune::PruneObserver>,
    /// Index of the last stable cache prefix item, set by higher layers.
    /// Plumbed into [`Request::cache_anchor`] at request build time.
    cache_anchor: Option<usize>,
    /// Conversation-scoped cache key, set by higher layers. Plumbed into
    /// [`Request::cache_key`] at request build time. Callers should pass a
    /// stable conversation identifier when the backend benefits from one.
    cache_key: Option<String>,
    /// State marker
    _state: PhantomData<(S, A)>,
}

impl<C: LlmClient, S: EngineState, A: Send + Sync> Engine<C, S, A> {
    fn start_logical_run(&mut self) {
        self.active_run_turn_count = Some(0);
        self.active_run_id = Some(InterceptorRunId(self.next_run_id));
        self.next_run_id = self.next_run_id.wrapping_add(1).max(1);
        self.interceptor_invocation_count = 0;
        self.last_run_exit_observer_failure = None;
    }

    fn ensure_logical_run(&mut self) {
        self.active_run_turn_count.get_or_insert(0);
        if self.active_run_id.is_none() {
            self.active_run_id = Some(InterceptorRunId(self.next_run_id));
            self.next_run_id = self.next_run_id.wrapping_add(1).max(1);
            self.interceptor_invocation_count = 0;
        }
    }

    fn interceptor_invocation(
        &mut self,
        phase: InterceptorPhase,
        turn_id: Option<usize>,
        call_id: Option<InterceptorCallId>,
        tool_call: usize,
    ) -> InterceptorInvocation {
        let invocation = self.interceptor_invocation_count;
        self.interceptor_invocation_count = self.interceptor_invocation_count.saturating_add(1);
        InterceptorInvocation {
            run_id: self
                .active_run_id
                .expect("logical run identity must exist before interception"),
            turn_id: turn_id.map(|value| InterceptorTurnId(value as u64)),
            call_id,
            phase,
            counters: InterceptorCounters {
                invocation: InterceptorCounter::from_usize(invocation),
                engine_turn: InterceptorCounter::from_usize(self.turn_count),
                run_turn: InterceptorCounter::from_usize(
                    self.active_run_turn_count.unwrap_or_default(),
                ),
                llm_call: InterceptorCounter::from_usize(self.llm_call_count),
                tool_batch: InterceptorCounter::from_usize(self.tool_execution_batch_count),
                tool_call: InterceptorCounter::from_usize(tool_call),
            },
        }
    }

    fn finish_logical_run(&mut self, exit: &EngineRunExit) {
        if !matches!(exit, EngineRunExit::Paused | EngineRunExit::Yielded) {
            self.active_run_turn_count = None;
            self.active_run_id = None;
        }
    }

    fn drain_cancel_queue(&mut self) {
        while self.cancel_rx.try_recv().is_ok() {}
    }

    fn drain_pause_queue(&mut self) {
        while self.pause_rx.try_recv().is_ok() {}
    }

    /// Discard pending interruption notifications while the engine is idle.
    ///
    /// Cancellation and pause are running-turn control signals. Callers that own
    /// a higher level run state can use this before starting a new turn so an old
    /// idle signal does not poison the next request, while interruption queued
    /// after the run has been accepted remains observable by the turn loop.
    pub fn clear_pending_cancel(&mut self) {
        self.drain_cancel_queue();
        self.drain_pause_queue();
    }

    fn try_cancelled(&mut self) -> bool {
        use tokio::sync::mpsc::error::TryRecvError;
        match self.cancel_rx.try_recv() {
            Ok(()) => true,
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => true,
        }
    }

    /// Register a text block observer with scoped callbacks.
    ///
    /// The setup closure is called once per text block. Inside it, register
    /// `on_delta` and/or `on_stop` callbacks on the provided scope.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// engine.on_text_block(|block| {
    ///     block.on_delta(|text| print!("{}", text));
    ///     block.on_stop(|full_text| println!("\n--- {} chars ---", full_text.len()));
    /// });
    /// ```
    pub fn on_text_block(
        &mut self,
        setup: impl FnMut(&mut TextBlockScope) + Send + Sync + 'static,
    ) {
        self.timeline.on_text_block(ClosureTextBlockHandler {
            setup: Box::new(setup),
        });
    }

    /// Register a thinking block observer with scoped callbacks.
    ///
    /// Mirrors `on_text_block`. Some providers don't expose plaintext
    /// reasoning content; in that case the block fires Start and Stop
    /// with no Delta in between, and `on_stop` receives an empty string.
    pub fn on_thinking_block(
        &mut self,
        setup: impl FnMut(&mut ThinkingBlockScope) + Send + Sync + 'static,
    ) {
        self.timeline
            .on_thinking_block(ClosureThinkingBlockHandler {
                setup: Box::new(setup),
            });
    }

    /// Register a tool use block observer with scoped callbacks.
    ///
    /// The setup closure receives `&ToolUseBlockStart` (containing `id` and `name`)
    /// and a scope for registering `on_delta` and `on_stop` callbacks.
    ///
    /// `on_stop` receives a fully assembled `&ToolCall` with parsed JSON input.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// engine.on_tool_use_block(|start, block| {
    ///     println!("Tool: {} ({})", start.name, start.id);
    ///     block.on_delta(|json| { /* streaming JSON fragment */ });
    ///     block.on_stop(|call| println!("Done: {}", call.name));
    /// });
    /// ```
    pub fn on_tool_use_block(
        &mut self,
        setup: impl FnMut(&ToolUseBlockStart, &mut ToolUseBlockScope) + Send + Sync + 'static,
    ) {
        self.timeline.on_tool_use_block(ClosureToolUseBlockHandler {
            setup: Box::new(setup),
        });
    }

    /// Register a usage event callback.
    pub fn on_usage(&mut self, callback: impl FnMut(&UsageEvent) + Send + Sync + 'static) {
        self.timeline.on_usage(ClosureMetaHandler {
            callback,
            _kind: PhantomData::<UsageKind>,
        });
    }

    /// Register a status event callback.
    pub fn on_status(&mut self, callback: impl FnMut(&StatusEvent) + Send + Sync + 'static) {
        self.timeline.on_status(ClosureMetaHandler {
            callback,
            _kind: PhantomData::<StatusKind>,
        });
    }

    /// Register an error event callback.
    pub fn on_error(&mut self, callback: impl FnMut(&ErrorEvent) + Send + Sync + 'static) {
        self.timeline.on_error(ClosureMetaHandler {
            callback,
            _kind: PhantomData::<ErrorKind>,
        });
    }

    /// Register an AgentTurn-start callback (receives the AgentTurn
    /// index from `turn_count`).
    ///
    /// Today fires 1:1 with the per-LLM-call boundary because retry is
    /// not yet implemented. Once retry lands, this will fire only once
    /// per AgentTurn (= retried LlmCall group with identical input).
    pub fn on_turn_start(&mut self, callback: impl Fn(usize) + Send + Sync + 'static) {
        self.turn_start_cbs.push(Box::new(callback));
    }

    /// Register an LlmCall-start callback (receives the LlmCall index
    /// from `llm_call_count`). Fires once per LLM generation request,
    /// retries included.
    pub fn on_llm_call_start(&mut self, callback: impl Fn(usize) + Send + Sync + 'static) {
        self.llm_call_start_cbs.push(Box::new(callback));
    }

    /// Register an LlmCall-end callback.
    pub fn on_llm_call_end(&mut self, callback: impl Fn(usize) + Send + Sync + 'static) {
        self.llm_call_end_cbs.push(Box::new(callback));
    }

    /// Register a transport-level retry callback.
    pub fn on_llm_retry(
        &mut self,
        callback: impl Fn(usize, &LlmRetryNotice) + Send + Sync + 'static,
    ) {
        self.llm_retry_cbs.push(Box::new(callback));
    }

    /// Register a stream continuation callback.
    pub fn on_llm_continuation(
        &mut self,
        callback: impl Fn(usize, u32, u32, &str) + Send + Sync + 'static,
    ) {
        self.llm_continuation_cbs.push(Box::new(callback));
    }

    fn emit_llm_continuation(
        &self,
        llm_call: usize,
        attempt: u32,
        max_attempts: u32,
        reason: &str,
    ) {
        for cb in &self.llm_continuation_cbs {
            cb(llm_call, attempt, max_attempts, reason);
        }
    }

    /// Register a raw normalized stream event callback.
    pub fn on_stream_event(
        &mut self,
        callback: impl Fn(usize, usize, &Event) + Send + Sync + 'static,
    ) {
        self.stream_event_cbs.push(Box::new(callback));
    }

    fn emit_stream_event(&self, turn: usize, llm_call: usize, event: &Event) {
        for cb in &self.stream_event_cbs {
            cb(turn, llm_call, event);
        }
    }

    /// Register a pre-stream lifecycle trace callback.
    pub fn on_lifecycle_trace(
        &mut self,
        callback: impl Fn(usize, usize, &str, &Value) + Send + Sync + 'static,
    ) {
        self.lifecycle_trace_cbs.push(Arc::new(callback));
    }

    fn emit_lifecycle_trace(&self, turn: usize, llm_call: usize, label: &str, data: Value) {
        for cb in &self.lifecycle_trace_cbs {
            cb(turn, llm_call, label, &data);
        }
    }

    fn attach_transport_trace(&self, request: Request, turn: usize, llm_call: usize) -> Request {
        if self.lifecycle_trace_cbs.is_empty() {
            return request;
        }

        // A transport may retain a request after its Engine has stopped. Trace
        // observation must not extend the owner's Store/writer lifetime.
        let callbacks = self
            .lifecycle_trace_cbs
            .iter()
            .map(Arc::downgrade)
            .collect::<Vec<_>>();
        request.transport_trace(move |label, data| {
            for cb in &callbacks {
                if let Some(cb) = cb.upgrade() {
                    cb(turn, llm_call, label, &data);
                }
            }
        })
    }

    /// Register a non-fatal warning callback.
    ///
    /// The callback is invoked with a short human-readable message
    /// whenever the Engine encounters a condition that should be
    /// surfaced to a human (e.g. a provider-rejected image). Tool output
    /// byte-cap truncation is reported in the tool result, not this channel.
    /// This channel is separate from `tracing::warn!`, which remains
    /// in place for developer logs.
    pub fn on_warning(&mut self, callback: impl Fn(&str) + Send + Sync + 'static) {
        self.warning_cbs.push(Box::new(callback));
    }

    fn emit_warning(&self, message: &str) {
        for cb in &self.warning_cbs {
            cb(message);
        }
    }

    /// Register a callback invoked once per completed tool execution.
    ///
    /// Fired after `content` truncation from `tool_output_limits` and terminal
    /// history commit, before `post_tool_call` policy. The callback observes
    /// exactly what is persisted even if that policy is interrupted. Intended
    /// for callers that need to forward tool results to clients.
    pub fn on_tool_result(&mut self, callback: impl Fn(&ToolResult) + Send + Sync + 'static) {
        self.tool_result_cbs.push(Box::new(callback));
    }

    fn emit_tool_result(&self, result: &ToolResult) {
        for cb in &self.tool_result_cbs {
            cb(result);
        }
    }

    /// Register a fallible callback invoked before an item enters engine
    /// history. Returning an error rejects that item and aborts the turn.
    pub fn on_history_append(
        &mut self,
        callback: impl Fn(&Item) -> Result<(), String> + Send + Sync + 'static,
    ) {
        self.history_append_cbs.push(Box::new(callback));
    }

    /// Set the host's durable commit gate for correcting a rejected ViewImage
    /// result. The original annotation/identity must be preserved. A failed
    /// commit leaves both history and the outgoing request untouched.
    pub fn set_image_rejection_handler(
        &mut self,
        handler: impl Fn(&HistoryEntry<A>, &Item) -> Result<(), String> + Send + Sync + 'static,
    ) {
        self.image_rejection_handler = Some(Box::new(handler));
    }

    fn emit_history_append(&self, item: &Item) -> Result<(), EngineError> {
        for cb in &self.history_append_cbs {
            cb(item).map_err(EngineError::HistoryAppend)?;
        }
        Ok(())
    }

    fn append_history_items(
        &mut self,
        history: &mut History<A>,
        items: impl IntoIterator<Item = Item>,
        annotate: &mut impl FnMut(&Item) -> Result<A, String>,
    ) -> Result<(), EngineError> {
        for item in items {
            self.emit_history_append(&item)?;
            history
                .append_with(item, annotate)
                .map_err(EngineError::HistoryAppend)?;
        }
        Ok(())
    }

    fn request_trace_payload(&self, request: &Request) -> Value {
        items_trace_payload(
            &request.items,
            request.tools.len(),
            request.cache_anchor,
            request.cache_key.is_some(),
        )
    }

    /// Register an AgentTurn-end callback. See [`on_turn_start`](Self::on_turn_start)
    /// for the 1:1-vs-N relation with `LlmCall*`.
    pub fn on_turn_end(&mut self, callback: impl Fn(usize) + Send + Sync + 'static) {
        self.turn_end_cbs.push(Box::new(callback));
    }

    /// Get a shared tool server handle.
    pub fn tool_server_handle(&self) -> ToolServerHandle {
        self.tool_server.clone()
    }

    /// Set the interceptor for control-flow decisions.
    ///
    /// The interceptor governs approval, skip, pause, and abort decisions
    /// at key points in the execution loop. If not set, the default
    /// interceptor is used (all Continue / Finish).
    pub fn set_interceptor(&mut self, interceptor: impl Interceptor<A> + 'static) {
        self.interceptor = Box::new(interceptor);
    }

    /// Configure the prune projection applied to each outgoing request
    /// context.
    ///
    /// Both this and [`set_savings_estimator`](Self::set_savings_estimator)
    /// must be set for the projection to fire; missing either one is a
    /// no-op. See the crate-level [`prune`](crate::prune) docs for the
    /// semantics.
    pub fn set_prune_config(&mut self, config: Option<crate::prune::PruneConfig>) {
        self.prune_config = config;
    }

    /// Inject the callback used to estimate prefix token counts for prune's
    /// protected-token boundary.
    ///
    /// The callback is invoked with the *request context* (a clone of
    /// history). It must be pure/idempotent since it may be called once per
    /// LLM request. Returning `NoData` estimates makes prune skip as if no
    /// candidates existed.
    pub fn set_token_estimator(&mut self, estimator: Option<crate::prune::TokenEstimator>) {
        self.token_estimator = estimator;
    }

    /// Inject the callback used to estimate token savings for a prune
    /// candidate range.
    ///
    /// The callback is invoked with the *request context* (a clone of
    /// history) and the candidate index range. It must be pure/idempotent
    /// since it may be called once per LLM request. Return `0` to signal
    /// "no data" or "refuse to prune".
    pub fn set_savings_estimator(&mut self, estimator: Option<crate::prune::SavingsEstimator>) {
        self.savings_estimator = estimator;
    }

    /// Install an observer notified after each prune evaluation pass.
    ///
    /// Fires once per outgoing LLM request (the same point as the
    /// `prune_config` / `savings_estimator` pair), regardless of whether
    /// projection actually applied. Intended for upper layers that want
    /// to instrument fire/skip rates without owning the prune logic.
    pub fn set_prune_observer(&mut self, observer: Option<crate::prune::PruneObserver>) {
        self.prune_observer = observer;
    }

    /// Mark an index into the current history as a stable, cacheable
    /// prefix boundary. The value is included in each outgoing
    /// [`Request`] via [`Request::cache_anchor`] — caching-aware
    /// providers (Anthropic) place a long-lived breakpoint there.
    ///
    /// Pass `None` to clear. Typically set by layers that compact the
    /// conversation: after a compaction rebuilds history starting with a
    /// summary item, the anchor is `Some(0)`.
    pub fn set_cache_anchor(&mut self, anchor: Option<usize>) {
        self.cache_anchor = anchor;
    }

    /// Set the conversation-scoped cache key. Plumbed into each outgoing
    /// [`Request`] via [`Request::cache_key`] — caching-aware providers
    /// that scope cache by an explicit key (OpenAI Responses) read it as
    /// `prompt_cache_key`. Pass `None` to clear.
    pub fn set_cache_key(&mut self, key: Option<String>) {
        self.cache_key = key;
    }

    /// Get a mutable reference to the timeline (for additional handler registration)
    pub fn timeline_mut(&mut self) -> &mut Timeline {
        &mut self.timeline
    }

    /// Get a reference to the LLM client.
    pub fn client(&self) -> &C {
        &self.client
    }

    /// Borrow caller-owned annotated history entries.
    pub fn history<'h>(&self, history: &'h History<A>) -> &'h [HistoryEntry<A>] {
        history.entries()
    }

    /// Get a reference to the system prompt
    pub fn get_system_prompt(&self) -> Option<&str> {
        self.system_prompt.as_deref()
    }

    /// Get the current AgentTurn count.
    ///
    /// AgentTurn is a maximal run of LLM generation calls with identical
    /// input; today retry is unimplemented so this is also the LLM call
    /// count. Use [`llm_call_count`](Self::llm_call_count) when the
    /// caller specifically needs the per-LLM-call number.
    pub fn turn_count(&self) -> usize {
        self.turn_count
    }

    /// Get the AgentTurns consumed by an interrupted logical run.
    ///
    /// `Some` is retained only while Pause or Yield permits a later
    /// [`resume`](Self::resume). Terminal outcomes return this to `None`.
    pub fn last_run_exit_observer_failure(&self) -> Option<&InterceptorFailure> {
        self.last_run_exit_observer_failure.as_ref()
    }

    pub fn active_run_turn_count(&self) -> Option<usize> {
        self.active_run_turn_count
    }

    /// Restore the persisted turn budget of an interrupted logical run.
    ///
    /// Session owners restore this together with the cumulative turn count and
    /// history. `None` means there is no resumable logical run and the next
    /// [`resume`](Self::resume) starts a fresh budget.
    pub fn set_active_run_turn_count(&mut self, turn_count: Option<usize>) {
        self.active_run_turn_count = turn_count;
        if turn_count.is_none() {
            self.active_run_id = None;
        } else if self.active_run_id.is_none() {
            self.active_run_id = Some(InterceptorRunId(self.next_run_id));
            self.next_run_id = self.next_run_id.wrapping_add(1).max(1);
            self.interceptor_invocation_count = 0;
        }
    }

    /// Get the current LlmCall count (per-Engine running counter, never
    /// collapsed by retry).
    pub fn llm_call_count(&self) -> usize {
        self.llm_call_count
    }

    /// Get a reference to the current request configuration
    pub fn request_config(&self) -> &RequestConfig {
        &self.request_config
    }

    /// Set maximum tokens
    ///
    /// This setting is independent of cache lock and applies to each request.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// engine.set_max_tokens(4096);
    /// ```
    pub fn set_max_tokens(&mut self, max_tokens: u32) {
        self.request_config.max_tokens = Some(max_tokens);
    }

    /// Set temperature
    ///
    /// Set in the range of 0.0 to 1.0 (or 2.0).
    /// Lower values produce more deterministic output, higher values produce more diverse output.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// engine.set_temperature(0.7);
    /// ```
    pub fn set_temperature(&mut self, temperature: f32) {
        self.request_config.temperature = Some(temperature);
    }

    /// Set top_p (nucleus sampling)
    ///
    /// # Examples
    ///
    /// ```ignore
    /// engine.set_top_p(0.9);
    /// ```
    pub fn set_top_p(&mut self, top_p: f32) {
        self.request_config.top_p = Some(top_p);
    }

    /// Set top_k
    ///
    /// Specifies the top k tokens to consider when selecting tokens.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// engine.set_top_k(40);
    /// ```
    pub fn set_top_k(&mut self, top_k: u32) {
        self.request_config.top_k = Some(top_k);
    }

    /// Add a stop sequence
    ///
    /// # Examples
    ///
    /// ```ignore
    /// engine.add_stop_sequence("\n\n");
    /// ```
    pub fn add_stop_sequence(&mut self, sequence: impl Into<String>) {
        self.request_config.stop_sequences.push(sequence.into());
    }

    /// Clear stop sequences
    pub fn clear_stop_sequences(&mut self) {
        self.request_config.stop_sequences.clear();
    }

    /// Get the cancel notification sender
    pub fn cancel_sender(&self) -> mpsc::Sender<()> {
        self.cancel_tx.clone()
    }

    /// Get the safe-boundary pause notification sender.
    pub fn pause_sender(&self) -> mpsc::Sender<()> {
        self.pause_tx.clone()
    }

    /// Select the deadline policy applied to already-started provider operations.
    /// Worker/controller layers own this lifecycle policy; Agen owns only the
    /// mechanical terminalization of each call.
    pub fn set_tool_execution_policy(&mut self, policy: ToolExecutionPolicy) {
        self.tool_execution_policy = policy;
    }

    pub fn tool_execution_policy(&self) -> ToolExecutionPolicy {
        self.tool_execution_policy
    }

    /// Set request configuration at once
    pub fn set_request_config(&mut self, config: RequestConfig) {
        self.request_config = config;
    }

    /// Cancel execution
    ///
    /// Interrupts currently running streaming or tool execution.
    /// EngineError::Cancelled is returned at the next event loop checkpoint.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use std::sync::Arc;
    /// let engine = Arc::new(Mutex::new(Engine::new(client)));
    ///
    /// // Run in another thread
    /// let worker_clone = engine.clone();
    /// tokio::spawn(async move {
    ///     let mut w = worker_clone.lock().unwrap();
    ///     w.run("Long task...").await
    /// });
    ///
    /// // Cancel
    /// engine.lock().unwrap().cancel();
    /// ```
    pub fn cancel(&self) {
        let _ = self.cancel_tx.try_send(());
    }

    /// Check if cancelled
    pub fn is_cancelled(&mut self) -> bool {
        self.try_cancelled()
    }

    /// Generate list of ToolDefinitions for LLM from registered tools
    fn build_tool_definitions(&self) -> Vec<ToolDefinition> {
        self.tool_server.tool_definitions_sorted()
    }

    /// Build assistant response items from reasoning items, text blocks, and tool calls.
    ///
    /// Reasoning items precede other assistant output for both Anthropic and
    /// OpenAI Responses. This also satisfies newer Anthropic models' requirement
    /// that thinking blocks appear at the start of the assistant message.
    fn build_assistant_items(
        &self,
        reasoning_items: &[crate::llm_client::event::ReasoningBlockData],
        text_blocks: &[String],
        tool_calls: &[ToolCall],
    ) -> Vec<Item> {
        let mut items = Vec::new();

        for r in reasoning_items {
            let mut item = Item::reasoning(r.text.clone().unwrap_or_default());
            if let Some(id) = &r.id {
                item = item.with_id(id);
            }
            if !r.summary.is_empty() {
                item = item.with_reasoning_summary(r.summary.clone());
            }
            if let Some(enc) = &r.encrypted_content {
                item = item.with_encrypted_content(enc);
            }
            if let Some(sig) = &r.signature {
                item = item.with_signature(sig);
            }
            items.push(item);
        }

        // Add text as assistant message if present
        let text = text_blocks.join("");
        if !text.is_empty() {
            items.push(Item::assistant_message(text));
        }

        // Add tool calls as ToolCall items
        for call in tool_calls {
            items.push(Item::tool_call_json(
                &call.id,
                &call.name,
                call.input.clone(),
            ));
        }

        items
    }

    /// Build a request
    fn build_request(&self, tool_definitions: &[ToolDefinition], context: &[Item]) -> Request {
        let mut request = Request::new();

        // Set system prompt
        if let Some(ref system) = self.system_prompt {
            request = request.system(system);
        }

        // History keeps terminal tool outputs in completion order so each
        // result can be committed immediately. Providers, however, expect a
        // deterministic projection matching the assistant's ToolCall order.
        let projection = materialize_provider_history(context);
        let projected_cache_anchor = self
            .cache_anchor
            .and_then(|anchor| projection.original_to_projected_index.get(anchor).copied());
        request = request.items(projection.items);

        // Add tool definitions
        for tool_def in tool_definitions {
            request = request.tool(tool_def.clone());
        }

        // Apply request configuration
        request = request.config(self.request_config.clone());

        // Attach the cache prefix anchor (may be narrower than `context`
        // if the prune projection trimmed items from the head — keep it
        // in range).
        request.cache_anchor = projected_cache_anchor;
        request.cache_key = self.cache_key.clone();

        request
    }

    async fn finalize_run_exit(
        &mut self,
        history: &History<A>,
        result: Result<EngineResult, EngineError>,
    ) -> EngineRunExit {
        let exit = EngineRunExit::from(result);
        let invocation = self.interceptor_invocation(InterceptorPhase::RunExit, None, None, 0);
        self.last_run_exit_observer_failure = None;
        if let Err(error) = self
            .interceptor
            .on_run_exit(RunExitContext {
                invocation,
                exit: &exit,
                history: history.entries(),
            })
            .await
        {
            self.last_run_exit_observer_failure =
                Some(InterceptorFailure::new(InterceptorPhase::RunExit, error));
        }
        self.finish_logical_run(&exit);
        exit
    }

    /// Classify unanswered tool calls for safe resume. Calls with a persisted
    /// execution identity were already handed to a provider and are never rerun.
    fn get_unanswered_tool_calls(&self, history: &History<A>) -> (Vec<ToolCall>, Vec<String>) {
        let mut pending_calls = Vec::new();
        let mut started_call_ids = Vec::new();
        for entry in unanswered_tool_call_entries(history) {
            if let Item::ToolCall {
                call_id,
                name,
                arguments,
                execution_id,
                status,
                ..
            } = &entry.item
            {
                if execution_id.is_some() || *status == Some(ItemStatus::InProgress) {
                    started_call_ids.push(call_id.clone());
                    continue;
                }
                let input = serde_json::from_str::<Value>(arguments)
                    .ok()
                    .filter(Value::is_object)
                    .unwrap_or(Value::Null);
                pending_calls.push(ToolCall {
                    id: call_id.clone(),
                    name: name.clone(),
                    input,
                });
            }
        }

        (pending_calls, started_call_ids)
    }

    fn append_early_tool_call(
        &mut self,
        history: &mut History<A>,
        annotate: &mut impl FnMut(&Item) -> Result<A, String>,
        call: &ToolCall,
        call_index: usize,
        execution_id: Option<String>,
    ) -> Result<(), EngineError> {
        let status = if execution_id.is_some() {
            ItemStatus::InProgress
        } else {
            ItemStatus::Completed
        };
        let item = Item::tool_call_json(&call.id, &call.name, call.input.clone())
            .with_tool_execution_metadata(call_index, execution_id)
            .with_status(status);
        self.append_history_items(history, std::iter::once(item), annotate)
    }

    async fn admit_early_tool_calls(
        &mut self,
        history: &mut History<A>,
        annotate: &mut impl FnMut(&Item) -> Result<A, String>,
        batch: &mut EarlyToolExecutionBatch,
        tool_calls: Vec<crate::timeline::CollectedToolCall>,
    ) -> Result<EarlyToolAdmission, EngineError> {
        for collected in tool_calls {
            let call_index = collected.call_index;
            let mut tool_call = collected.call;
            if !batch.seen_call_ids.insert(tool_call.id.clone()) {
                warn!(call_id = %tool_call.id, "Ignoring duplicate completed tool-call event");
                continue;
            }
            batch.calls.push((call_index, tool_call.clone()));
            let expected_tool_use_id = tool_call.id.clone();
            let context = ToolExecutionContext::new(&tool_call.id, &batch.batch_id, call_index);

            if !tool_call.input.is_object() {
                self.append_early_tool_call(
                    history,
                    annotate,
                    &tool_call,
                    call_index,
                    Some(context.execution_id()),
                )?;
                batch.synthetic_results.push_back(ToolResult::error(
                    &tool_call.id,
                    "Tool arguments must be one complete JSON object",
                ));
                batch.dispatched_any = true;
                continue;
            }

            let Some((meta, tool)) = self.tool_server.get_tool(&tool_call.name) else {
                self.append_early_tool_call(
                    history,
                    annotate,
                    &tool_call,
                    call_index,
                    Some(context.execution_id()),
                )?;
                batch.synthetic_results.push_back(ToolResult::error(
                    &tool_call.id,
                    self.interceptor.unavailable_tool_message(&tool_call.name),
                ));
                batch.dispatched_any = true;
                continue;
            };

            let invocation = self.interceptor_invocation(
                InterceptorPhase::PreToolCall,
                Some(self.turn_count),
                Some(InterceptorCallId::Tool(expected_tool_use_id.clone())),
                call_index,
            );
            let mut info = ToolCallInfo {
                invocation,
                history: history.entries(),
                call: tool_call.clone(),
                meta,
                tool,
                context,
            };
            let action = await_tool_policy(
                self.interceptor.pre_tool_call(&mut info),
                InterceptorPhase::PreToolCall,
                &mut self.cancel_rx,
                &mut self.pause_rx,
            )
            .await;
            let action = match action {
                Ok(action) => action,
                Err(error @ (EngineError::PauseRequested | EngineError::Cancelled)) => {
                    self.append_early_tool_call(history, annotate, &tool_call, call_index, None)?;
                    batch.dispatched_any = true;
                    return match error {
                        EngineError::PauseRequested => Ok(EarlyToolAdmission::Pause),
                        _ => Err(error),
                    };
                }
                Err(error) => return Err(error),
            };
            if info.call.id != expected_tool_use_id {
                return Err(InterceptorFailure::new(
                    InterceptorPhase::PreToolCall,
                    InterceptorError::new(
                        InterceptorErrorCategory::ContractViolation,
                        "pre-tool interceptor changed immutable tool call identity",
                    ),
                )
                .into());
            }
            let ToolCallInfo {
                call,
                meta,
                tool,
                mut context,
                ..
            } = info;
            tool_call = call;
            context.call_id = tool_call.id.clone();
            if let PreToolAction::SyntheticResult(result) = &action
                && result.tool_use_id != expected_tool_use_id
            {
                return Err(InterceptorFailure::new(
                    InterceptorPhase::PreToolCall,
                    InterceptorError::new(
                        InterceptorErrorCategory::ContractViolation,
                        "synthetic tool result changed immutable tool call identity",
                    ),
                )
                .into());
            }
            let execution_id = if matches!(action, PreToolAction::Pause) {
                None
            } else {
                Some(context.execution_id())
            };
            self.append_early_tool_call(history, annotate, &tool_call, call_index, execution_id)?;
            // Policy runs before this call exists in history. Only the successful
            // append's annotation may bind the identity, overriding hook changes.
            context.logical_call_id = history
                .entries()
                .last()
                .and_then(|entry| self.interceptor.logical_tool_call_id(&entry.annotation));
            batch.call_info_map.insert(
                tool_call.id.clone(),
                (tool_call.clone(), meta, tool.clone(), context.clone()),
            );

            match action {
                PreToolAction::Continue => {
                    let attempt_id = context.execution_id();
                    batch
                        .attempt_fence
                        .register(tool_call.id.clone(), attempt_id.clone());
                    batch
                        .started_calls
                        .push((tool_call.id.clone(), attempt_id.clone()));
                    let input_json = serde_json::to_string(&tool_call.input).unwrap_or_default();
                    let call_id = tool_call.id.clone();
                    let (handle, terminal) = ToolExecutionHandle::start(tool, input_json, context);
                    batch.execution_handles.insert(call_id.clone(), handle);
                    batch.futures.push(Box::pin(async move {
                        let result = match terminal.await {
                            ToolExecutionTerminal::Confirmed(Ok(output)) => {
                                ToolResult::from_output(&call_id, output)
                            }
                            ToolExecutionTerminal::Confirmed(Err(error)) => {
                                ToolResult::from_error(&call_id, error)
                            }
                            ToolExecutionTerminal::OutcomeUnknown => {
                                ToolResult::outcome_unknown(&call_id)
                            }
                        };
                        (attempt_id, result)
                    }));
                    batch.dispatched_any = true;
                }
                PreToolAction::SyntheticResult(result) => {
                    batch.synthetic_results.push_back(result);
                    batch.dispatched_any = true;
                }
                PreToolAction::Skip => {
                    batch.synthetic_results.push_back(ToolResult::error(
                        &tool_call.id,
                        "Tool execution skipped by interceptor",
                    ));
                    batch.dispatched_any = true;
                }
                PreToolAction::Abort(reason) => {
                    batch.synthetic_results.push_back(ToolResult::error(
                        &tool_call.id,
                        format!("Tool execution aborted: {reason}"),
                    ));
                    batch.dispatched_any = true;
                    return Err(EngineError::Aborted(reason));
                }
                PreToolAction::Pause => {
                    batch.dispatched_any = true;
                    return Ok(EarlyToolAdmission::Pause);
                }
            }
        }
        Ok(EarlyToolAdmission::Continue)
    }

    async fn commit_early_synthetic_results(
        &mut self,
        history: &mut History<A>,
        annotate: &mut impl FnMut(&Item) -> Result<A, String>,
        batch: &mut EarlyToolExecutionBatch,
    ) -> Result<(), EngineError> {
        while let Some(result) = batch.synthetic_results.pop_front() {
            self.finalize_and_commit_tool_result(
                history,
                annotate,
                result,
                None,
                batch.turn_id,
                PostToolPolicyWait::Interruptible,
                &batch.call_info_map,
                &mut batch.attempt_fence,
                &mut batch.terminal_call_ids,
            )
            .await?;
        }
        Ok(())
    }

    async fn cancel_and_terminalize_early_batch(
        &mut self,
        history: &mut History<A>,
        annotate: &mut impl FnMut(&Item) -> Result<A, String>,
        batch: &mut EarlyToolExecutionBatch,
    ) -> Option<EngineError> {
        use futures::StreamExt as _;

        let mut batch_error = None;
        while let Some(result) = batch.synthetic_results.pop_front() {
            if let Err(error) = self
                .finalize_and_commit_tool_result(
                    history,
                    annotate,
                    result,
                    None,
                    batch.turn_id,
                    PostToolPolicyWait::Skip,
                    &batch.call_info_map,
                    &mut batch.attempt_fence,
                    &mut batch.terminal_call_ids,
                )
                .await
                && batch_error.is_none()
            {
                batch_error = Some(error);
            }
        }

        let cancellation_request_deadline =
            TokioInstant::now() + self.tool_execution_policy.cancellation_request_timeout;
        let cancellation_requests = batch
            .execution_handles
            .iter()
            .filter(|(call_id, _)| !batch.terminal_call_ids.contains(*call_id))
            .map(|(call_id, handle)| {
                let call_id = call_id.clone();
                let handle = handle.clone();
                async move {
                    (
                        call_id,
                        handle.cancel_before(cancellation_request_deadline).await,
                    )
                }
            });
        let cancellation_requests: FuturesUnordered<_> = cancellation_requests.collect();
        for (call_id, result) in cancellation_requests.collect::<Vec<_>>().await {
            if let Err(error) = result {
                warn!(%call_id, error = %error, "Tool cooperative cancellation request failed");
            }
        }

        let deadline =
            TokioInstant::now() + self.tool_execution_policy.terminal_confirmation_timeout;
        while !batch.futures.is_empty() {
            tokio::select! {
                biased;
                result = batch.futures.next() => {
                    let (attempt_id, result) = result.expect("non-empty FuturesUnordered");
                    if let Err(error) = self.finalize_and_commit_tool_result(
                        history,
                        annotate,
                        result,
                        Some(&attempt_id),
                        batch.turn_id,
                        PostToolPolicyWait::Skip,
                        &batch.call_info_map,
                        &mut batch.attempt_fence,
                        &mut batch.terminal_call_ids,
                    ).await && batch_error.is_none() {
                        batch_error = Some(error);
                    }
                }
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }
        for (call_id, attempt_id) in &batch.started_calls {
            if !batch.attempt_fence.is_terminal(call_id) {
                if let Some(handle) = batch.execution_handles.get(call_id) {
                    handle.force_close();
                }
                if let Err(error) = self
                    .finalize_and_commit_tool_result(
                        history,
                        annotate,
                        ToolResult::outcome_unknown(call_id),
                        Some(attempt_id),
                        batch.turn_id,
                        PostToolPolicyWait::Skip,
                        &batch.call_info_map,
                        &mut batch.attempt_fence,
                        &mut batch.terminal_call_ids,
                    )
                    .await
                    && batch_error.is_none()
                {
                    batch_error = Some(error);
                }
            }
        }
        batch_error
    }

    async fn drain_early_tool_batch(
        &mut self,
        history: &mut History<A>,
        annotate: &mut impl FnMut(&Item) -> Result<A, String>,
        mut batch: EarlyToolExecutionBatch,
        force_cancel: bool,
        initial_pause_requested: bool,
    ) -> Result<ToolExecutionResult, EngineError> {
        if force_cancel {
            if let Some(error) = self
                .cancel_and_terminalize_early_batch(history, annotate, &mut batch)
                .await
            {
                return Err(error);
            }
            return Ok(ToolExecutionResult::Completed);
        }

        let mut pause_requested = initial_pause_requested;
        let mut pause_deadline = initial_pause_requested
            .then(|| TokioInstant::now() + self.tool_execution_policy.pause_safe_boundary_timeout);
        while let Some(result) = batch.synthetic_results.pop_front() {
            if let Err(error) = self
                .finalize_and_commit_tool_result(
                    history,
                    annotate,
                    result,
                    None,
                    batch.turn_id,
                    PostToolPolicyWait::for_pause_deadline(pause_deadline),
                    &batch.call_info_map,
                    &mut batch.attempt_fence,
                    &mut batch.terminal_call_ids,
                )
                .await
            {
                let cleanup_error = self
                    .cancel_and_terminalize_early_batch(history, annotate, &mut batch)
                    .await;
                return Err(cleanup_error.unwrap_or(error));
            }
        }

        while !batch.futures.is_empty() {
            tokio::select! {
                biased;
                result = batch.futures.next() => {
                    let (attempt_id, result) = result.expect("non-empty FuturesUnordered");
                    if let Err(error) = self.finalize_and_commit_tool_result(
                        history,
                        annotate,
                        result,
                        Some(&attempt_id),
                        batch.turn_id,
                        PostToolPolicyWait::for_pause_deadline(pause_deadline),
                        &batch.call_info_map,
                        &mut batch.attempt_fence,
                        &mut batch.terminal_call_ids,
                    ).await {
                        let cleanup_error = self
                            .cancel_and_terminalize_early_batch(history, annotate, &mut batch)
                            .await;
                        return Err(cleanup_error.unwrap_or(error));
                    }
                }
                pause = self.pause_rx.recv(), if !pause_requested => {
                    if pause.is_some() {
                        pause_requested = true;
                        pause_deadline = Some(
                            TokioInstant::now()
                                + self.tool_execution_policy.pause_safe_boundary_timeout,
                        );
                    }
                }
                _ = tokio::time::sleep_until(pause_deadline.unwrap_or_else(TokioInstant::now)), if pause_deadline.is_some() => {
                    if let Some(error) = self
                        .cancel_and_terminalize_early_batch(history, annotate, &mut batch)
                        .await {
                        return Err(error);
                    }
                    return Ok(ToolExecutionResult::Paused);
                }
                cancel = self.cancel_rx.recv() => {
                    if cancel.is_some() {
                        info!("Tool execution cancellation requested");
                    }
                    if let Some(error) = self
                        .cancel_and_terminalize_early_batch(history, annotate, &mut batch)
                        .await {
                        return Err(error);
                    }
                    return Err(EngineError::Cancelled);
                }
            }
        }
        Ok(if pause_requested {
            ToolExecutionResult::Paused
        } else {
            ToolExecutionResult::Completed
        })
    }

    /// Execute tools in parallel
    ///
    /// After running pre_tool_call hooks on all tools,
    /// executes approved tools in parallel and applies post_tool_call hooks to results.
    async fn execute_tools(
        &mut self,
        history: &mut History<A>,
        annotate: &mut impl FnMut(&Item) -> Result<A, String>,
        tool_calls: Vec<ToolCall>,
    ) -> Result<ToolExecutionResult, EngineError> {
        use futures::stream::{FuturesUnordered, StreamExt};

        // A pause observed before provider ownership starts leaves every call
        // NotStarted and therefore eligible for an explicit later retry.
        match check_policy_interruption(&mut self.cancel_rx, &mut self.pause_rx) {
            Ok(()) => {}
            Err(EngineError::PauseRequested) => return Ok(ToolExecutionResult::Paused),
            Err(error) => return Err(error),
        }

        // Map from tool call ID to (ToolCall, Meta, Tool, Context)
        // Retained because it's needed for PostToolCall hooks
        let turn_id = self.turn_count.saturating_sub(1);
        let mut call_info_map = HashMap::new();
        let mut synthetic_results = Vec::new();
        let batch_id = format!("tool-batch-{}", self.tool_execution_batch_count);
        self.tool_execution_batch_count += 1;

        let mut logical_call_ids: HashMap<String, VecDeque<Option<String>>> = HashMap::new();
        for entry in unanswered_tool_call_entries(history) {
            if let Item::ToolCall { call_id, .. } = &entry.item {
                logical_call_ids
                    .entry(call_id.clone())
                    .or_default()
                    .push_back(self.interceptor.logical_tool_call_id(&entry.annotation));
            }
        }

        // Phase 1: Apply pre_tool_call interceptor (determine skip/abort/synthetic result)
        let mut approved_calls = Vec::new();
        for (call_index, mut tool_call) in tool_calls.into_iter().enumerate() {
            let expected_tool_use_id = tool_call.id.clone();
            let logical_call_id = logical_call_ids
                .get_mut(&tool_call.id)
                .and_then(VecDeque::pop_front)
                .flatten();
            let context = ToolExecutionContext::new(&tool_call.id, &batch_id, call_index);
            if !tool_call.input.is_object() {
                synthetic_results.push(ToolResult::error(
                    &tool_call.id,
                    "Tool arguments must be one complete JSON object",
                ));
                continue;
            }
            if let Some((meta, tool)) = self.tool_server.get_tool(&tool_call.name) {
                let invocation = self.interceptor_invocation(
                    InterceptorPhase::PreToolCall,
                    Some(self.turn_count.saturating_sub(1)),
                    Some(InterceptorCallId::Tool(expected_tool_use_id.clone())),
                    call_index,
                );
                let mut info = ToolCallInfo {
                    invocation,
                    history: history.entries(),
                    call: tool_call.clone(),
                    meta,
                    tool,
                    context,
                };

                let pre_tool_action = match await_tool_policy(
                    self.interceptor.pre_tool_call(&mut info),
                    InterceptorPhase::PreToolCall,
                    &mut self.cancel_rx,
                    &mut self.pause_rx,
                )
                .await
                {
                    Ok(action) => action,
                    Err(EngineError::PauseRequested) => return Ok(ToolExecutionResult::Paused),
                    Err(error) => return Err(error),
                };
                if info.call.id != expected_tool_use_id {
                    return Err(InterceptorFailure::new(
                        InterceptorPhase::PreToolCall,
                        InterceptorError::new(
                            InterceptorErrorCategory::ContractViolation,
                            "pre-tool interceptor changed immutable tool call identity",
                        ),
                    )
                    .into());
                }
                match pre_tool_action {
                    PreToolAction::Continue => {}
                    PreToolAction::Skip => {
                        continue;
                    }
                    PreToolAction::SyntheticResult(result) => {
                        if result.tool_use_id != expected_tool_use_id {
                            return Err(InterceptorFailure::new(
                                InterceptorPhase::PreToolCall,
                                InterceptorError::new(
                                    InterceptorErrorCategory::ContractViolation,
                                    "synthetic tool result changed immutable tool call identity",
                                ),
                            )
                            .into());
                        }
                        let tool_call = info.call;
                        let mut context = info.context;
                        context.call_id = tool_call.id.clone();
                        context.logical_call_id = logical_call_id;
                        call_info_map.insert(
                            tool_call.id.clone(),
                            (tool_call, info.meta.clone(), info.tool.clone(), context),
                        );
                        synthetic_results.push(result);
                        continue;
                    }
                    PreToolAction::Abort(reason) => {
                        return Err(EngineError::Aborted(reason));
                    }
                    PreToolAction::Pause => {
                        return Ok(ToolExecutionResult::Paused);
                    }
                }

                // Reflect changes made by interceptor
                tool_call = info.call;
                let mut context = info.context;
                context.call_id = tool_call.id.clone();
                context.logical_call_id = logical_call_id;

                call_info_map.insert(
                    tool_call.id.clone(),
                    (
                        tool_call.clone(),
                        info.meta.clone(),
                        info.tool.clone(),
                        context.clone(),
                    ),
                );
                approved_calls.push((tool_call, context, Some(info.tool)));
            } else {
                // Unknown tools go into approved list as-is (will error at execution)
                let mut context = ToolExecutionContext::new(&tool_call.id, &batch_id, call_index);
                context.logical_call_id = logical_call_id;
                approved_calls.push((tool_call, context, None));
            }
        }

        // Recheck after all policies and immediately before provider ownership.
        // No tool task exists yet: these calls remain proven NotStarted.
        match check_policy_interruption(&mut self.cancel_rx, &mut self.pause_rx) {
            Ok(()) => {}
            Err(EngineError::PauseRequested) => return Ok(ToolExecutionResult::Paused),
            Err(error) => return Err(error),
        }

        // Phase 2: Execute approved tools in parallel. FuturesUnordered yields
        // each terminal result as soon as that call completes instead of
        // holding fast siblings behind the slowest call in the batch.
        let started_calls: Vec<_> = approved_calls
            .iter()
            .map(|(tool_call, context, _)| (tool_call.id.clone(), context.batch_id.clone()))
            .collect();
        let mut attempt_fence = ToolExecutionAttemptFence::default();
        for (call_id, attempt_id) in &started_calls {
            attempt_fence.register(call_id.clone(), attempt_id.clone());
        }
        let futures: FuturesUnordered<Pin<Box<dyn Future<Output = (String, ToolResult)> + Send>>> =
            FuturesUnordered::new();
        let mut execution_handles = HashMap::new();
        for (tool_call, context, tool) in approved_calls {
            let attempt_id = context.batch_id.clone();
            let input_json = serde_json::to_string(&tool_call.input).unwrap_or_default();
            let call_id = tool_call.id.clone();
            let future: Pin<Box<dyn Future<Output = (String, ToolResult)> + Send>> = match tool {
                None => {
                    let result = ToolResult::error(
                        &call_id,
                        self.interceptor.unavailable_tool_message(&tool_call.name),
                    );
                    Box::pin(async move { (attempt_id, result) })
                }
                Some(tool) => {
                    let (handle, terminal) = ToolExecutionHandle::start(tool, input_json, context);
                    execution_handles.insert(call_id.clone(), handle);
                    Box::pin(async move {
                        let result = match terminal.await {
                            ToolExecutionTerminal::Confirmed(Ok(output)) => {
                                ToolResult::from_output(&call_id, output)
                            }
                            ToolExecutionTerminal::Confirmed(Err(error)) => {
                                ToolResult::from_error(&call_id, error)
                            }
                            ToolExecutionTerminal::OutcomeUnknown => {
                                ToolResult::outcome_unknown(&call_id)
                            }
                        };
                        (attempt_id, result)
                    })
                }
            };
            futures.push(future);
        }

        // Synthetic results are already terminal and need no execution wait.
        // Commit them before polling ordinary calls so they obey the same
        // commit-before-publish boundary.
        let mut terminal_call_ids = HashSet::new();
        let mut pause_requested = false;
        let mut pause_deadline = None;
        let mut batch_error = None;
        let mut locally_enqueued_cancel = false;
        for result in synthetic_results {
            if let Err(error) = self
                .finalize_and_commit_tool_result(
                    history,
                    annotate,
                    result,
                    None,
                    turn_id,
                    PostToolPolicyWait::Interruptible,
                    &call_info_map,
                    &mut attempt_fence,
                    &mut terminal_call_ids,
                )
                .await
                && batch_error.is_none()
            {
                batch_error = Some(error);
            }
        }

        let mut futures = futures;
        if batch_error.is_some() && !futures.is_empty() {
            let _ = self.cancel_tx.try_send(());
            locally_enqueued_cancel = true;
        }
        while !futures.is_empty() {
            tokio::select! {
                // If cancellation and a completed result are both ready, drain
                // the completed result first. This preserves every terminal
                // output observed before the cancellation boundary.
                biased;
                result = futures.next() => {
                    let (attempt_id, result) =
                        result.expect("non-empty FuturesUnordered returns a result");
                    if let Err(error) = self.finalize_and_commit_tool_result(
                        history,
                        annotate,
                        result,
                        Some(&attempt_id),
                        turn_id,
                        PostToolPolicyWait::for_pause_deadline(pause_deadline),
                        &call_info_map,
                        &mut attempt_fence,
                        &mut terminal_call_ids,
                    ).await {
                        if batch_error.is_none() {
                            batch_error = Some(error);
                        }
                        if !futures.is_empty() {
                            let _ = self.cancel_tx.try_send(());
                            locally_enqueued_cancel = true;
                        }
                    }
                }
                pause = self.pause_rx.recv(), if !pause_requested => {
                    if pause.is_some() {
                        // Pause first waits for already-started tools to reach a
                        // natural safe boundary. If they do not, Worker policy
                        // escalates to the same explicit cancel-and-confirm path.
                        pause_requested = true;
                        pause_deadline = Some(
                            TokioInstant::now()
                                + self.tool_execution_policy.pause_safe_boundary_timeout,
                        );
                    }
                }
                _ = tokio::time::sleep_until(pause_deadline.unwrap_or_else(TokioInstant::now)), if pause_deadline.is_some() => {
                    pause_deadline = None;
                    let _ = self.cancel_tx.try_send(());
                    locally_enqueued_cancel = true;
                }
                cancel = self.cancel_rx.recv() => {
                    if cancel.is_some() {
                        info!("Tool execution cancellation requested");
                    }

                    let cancellation_request_deadline = TokioInstant::now()
                        + self.tool_execution_policy.cancellation_request_timeout;
                    let cancellation_requests = execution_handles
                        .iter()
                        .filter(|(call_id, _)| !terminal_call_ids.contains(*call_id))
                        .map(|(call_id, handle)| {
                            let call_id = call_id.clone();
                            let handle = handle.clone();
                            async move {
                                (
                                    call_id,
                                    handle.cancel_before(cancellation_request_deadline).await,
                                )
                            }
                        });
                    let cancellation_requests: FuturesUnordered<_> =
                        cancellation_requests.collect();
                    for (call_id, result) in cancellation_requests.collect::<Vec<_>>().await {
                        if let Err(error) = result {
                            warn!(
                                %call_id,
                                error = %error,
                                "Tool cooperative cancellation request failed"
                            );
                        }
                    }

                    // Keep polling the original execution handles to their
                    // provider-confirmed terminal result until the caller-selected
                    // deadline. The execution remains owned even if this polling
                    // future is later dropped.
                    let deadline = TokioInstant::now()
                        + self.tool_execution_policy.terminal_confirmation_timeout;
                    while !futures.is_empty() {
                        tokio::select! {
                            biased;
                            result = futures.next() => {
                                let (attempt_id, result) =
                                    result.expect("non-empty FuturesUnordered returns a result");
                                if let Err(error) = self.finalize_and_commit_tool_result(
                                    history,
                                    annotate,
                                    result,
                                    Some(&attempt_id),
                                    turn_id,
                                    PostToolPolicyWait::Skip,
                                    &call_info_map,
                                    &mut attempt_fence,
                                    &mut terminal_call_ids,
                                ).await
                                    && batch_error.is_none()
                                {
                                    batch_error = Some(error);
                                }
                            }
                            _ = tokio::time::sleep_until(deadline) => break,
                        }
                    }

                    // Calls that did not confirm a terminal outcome inside the
                    // grace period are durably closed as OutcomeUnknown before
                    // Engine/Worker final status becomes observable.
                    for (call_id, attempt_id) in &started_calls {
                        if !attempt_fence.is_terminal(call_id) {
                            if let Some(handle) = execution_handles.get(call_id) {
                                handle.force_close();
                            }
                            if let Err(error) = self.finalize_and_commit_tool_result(
                                history,
                                annotate,
                                ToolResult::outcome_unknown(call_id),
                                Some(attempt_id),
                                turn_id,
                                PostToolPolicyWait::Skip,
                                &call_info_map,
                                &mut attempt_fence,
                                &mut terminal_call_ids,
                            ).await
                                && batch_error.is_none()
                            {
                                batch_error = Some(error);
                            }
                        }
                    }

                    self.timeline.abort_current_block();
                    if let Some(error) = batch_error.take() {
                        return Err(error);
                    }
                    if pause_requested {
                        return Ok(ToolExecutionResult::Paused);
                    }
                    return Err(EngineError::Cancelled);
                }
            }
        }

        // A result-biased ready sibling can empty the batch before the local
        // cancel signal is selected. Never let that current-batch signal leak
        // into the next run or resume call.
        if locally_enqueued_cancel {
            let _ = self.cancel_rx.try_recv();
        }
        if let Some(error) = batch_error {
            self.timeline.abort_current_block();
            return Err(error);
        }
        Ok(if pause_requested {
            ToolExecutionResult::Paused
        } else {
            ToolExecutionResult::Completed
        })
    }

    /// Bound the model-visible payload, durably append one terminal ToolResult,
    /// publish it, then await interruptible post-execution policy.
    async fn finalize_and_commit_tool_result(
        &mut self,
        history: &mut History<A>,
        annotate: &mut impl FnMut(&Item) -> Result<A, String>,
        mut tool_result: ToolResult,
        execution_attempt_id: Option<&str>,
        turn_id: usize,
        post_policy_wait: PostToolPolicyWait,
        call_info_map: &HashMap<
            String,
            (
                ToolCall,
                crate::tool::ToolMeta,
                Arc<dyn crate::tool::Tool>,
                ToolExecutionContext,
            ),
        >,
        attempt_fence: &mut ToolExecutionAttemptFence,
        terminal_call_ids: &mut HashSet<String>,
    ) -> Result<bool, EngineError> {
        let call_id = tool_result.tool_use_id.as_str();
        let may_commit = match execution_attempt_id {
            Some(attempt_id) => attempt_fence.can_commit(call_id, attempt_id),
            None => !terminal_call_ids.contains(call_id),
        };
        if !may_commit {
            warn!(
                call_id,
                execution_attempt_id,
                disposition = ?tool_result.disposition,
                "Ignoring stale or duplicate tool result after terminal output commit"
            );
            return Ok(false);
        }

        let call_info = call_info_map.get(&tool_result.tool_use_id);
        if tool_result.is_error && tool_result.disposition.is_success() {
            tool_result.disposition = ToolResultDisposition::Error;
        }
        tool_result.is_error = !tool_result.disposition.is_success();

        // Bound the terminal payload before committing it so the post-tool
        // interceptor observes exactly the model-visible durable result.
        let error_details_exceed_limit = tool_result.disposition == ToolResultDisposition::Error
            && self.tool_output_limits.as_ref().zip(call_info).is_some_and(
                |(limits, (call, _, _, _))| {
                    tool_result
                        .content
                        .as_ref()
                        .is_some_and(|content| content.len() > limits.limit_for(&call.name))
                },
            );
        if error_details_exceed_limit {
            // Execution details may be a required structured cause + domain result.
            // Never publish a partial JSON document as if it were a complete failure.
            tool_result.content = None;
            tool_result
                .summary
                .push_str(" Detailed failure result exceeds the output limit.");
        } else if let (Some(limits), Some((tool_call, _, _, _)), Some(content)) = (
            self.tool_output_limits.as_ref(),
            call_info,
            tool_result.content.as_mut(),
        ) {
            let limit = limits.limit_for(&tool_call.name);
            let before = content.len();
            truncate_content(content, limit);
            if content.len() != before {
                warn!(
                    tool = %tool_call.name,
                    before_bytes = before,
                    after_bytes = content.len(),
                    limit_bytes = limit,
                    "Tool output exceeded byte limit and was truncated"
                );
                // Truncation is a tool-result constraint, not an actionable
                // engine warning. The content marker tells the model to refine
                // its query; keep diagnostics in tracing, not user alerts.
            }
        }

        let item = Item::tool_result_item_with_disposition_and_attachments(
            &tool_result.tool_use_id,
            &tool_result.summary,
            tool_result.content.clone(),
            tool_result.disposition,
            tool_result.attachments.clone(),
        );
        self.append_history_items(history, std::iter::once(item), annotate)?;
        if let Some(attempt_id) = execution_attempt_id
            && !attempt_fence.commit_terminal(&tool_result.tool_use_id, attempt_id)
        {
            return Err(EngineError::ToolAttemptFence(
                "tool execution attempt fence changed during terminal commit".to_string(),
            ));
        }
        terminal_call_ids.insert(tool_result.tool_use_id.clone());
        debug!(
            tool = call_info
                .map(|(call, _, _, _)| call.name.as_str())
                .unwrap_or("unknown"),
            call_id = %tool_result.tool_use_id,
            execution_attempt_id,
            disposition = ?tool_result.disposition,
            "Tool execution terminalized"
        );
        self.emit_tool_result(&tool_result);

        if !matches!(post_policy_wait, PostToolPolicyWait::Skip)
            && let Some((tool_call, meta, tool, context)) = call_info
        {
            let invocation = self.interceptor_invocation(
                InterceptorPhase::PostToolCall,
                Some(turn_id),
                Some(InterceptorCallId::Tool(tool_call.id.clone())),
                context.call_index,
            );
            let info = ToolResultInfo {
                invocation,
                history: history.entries(),
                call: tool_call.clone(),
                result: tool_result,
                meta: meta.clone(),
                tool: tool.clone(),
                context: context.clone(),
            };
            let pause_deadline = post_policy_wait.pause_deadline();
            let post_tool_action = tokio::select! {
                biased;
                // Poll the existing safe-boundary deadline even when the Pause
                // that established it was consumed by an outer policy gate.
                _ = tokio::time::sleep_until(pause_deadline.unwrap_or_else(TokioInstant::now)), if pause_deadline.is_some() => {
                    return Err(EngineError::PauseRequested);
                }
                result = await_tool_policy(
                    self.interceptor.post_tool_call(&info),
                    InterceptorPhase::PostToolCall,
                    &mut self.cancel_rx,
                    &mut self.pause_rx,
                ) => result?,
            };
            if let PostToolAction::Abort(reason) = post_tool_action {
                return Err(EngineError::Aborted(reason));
            }
        }

        Ok(true)
    }

    /// Internal turn execution logic
    async fn run_turn_loop(
        &mut self,
        history: &mut History<A>,
        annotate: &mut impl FnMut(&Item) -> Result<A, String>,
    ) -> Result<EngineResult, EngineError> {
        let tool_definitions = self.build_tool_definitions();

        info!(
            item_count = history.len(),
            tool_count = tool_definitions.len(),
            "Starting engine run"
        );

        // Resume only calls durably proven not started. A persisted started
        // attempt without a terminal result is closed as OutcomeUnknown first.
        let (pending_tool_calls, started_call_ids) = self.get_unanswered_tool_calls(history);
        if !started_call_ids.is_empty() {
            let call_info_map = HashMap::new();
            let mut attempt_fence = ToolExecutionAttemptFence::default();
            let mut terminal_call_ids = HashSet::new();
            for call_id in started_call_ids {
                self.finalize_and_commit_tool_result(
                    history,
                    annotate,
                    ToolResult::outcome_unknown(&call_id),
                    None,
                    self.turn_count,
                    PostToolPolicyWait::Skip,
                    &call_info_map,
                    &mut attempt_fence,
                    &mut terminal_call_ids,
                )
                .await?;
            }
        }
        if !pending_tool_calls.is_empty() {
            info!(
                count = pending_tool_calls.len(),
                "Resuming pending tool calls"
            );
            if let Some(result) = self
                .execute_and_commit_tools(history, annotate, pending_tool_calls)
                .await?
            {
                return Ok(result);
            }
        }

        let mut stream_continuations: u32 = 0;
        let mut retry_state = StreamRetryState::default();
        let mut continuing_stream = false;
        loop {
            if self.try_cancelled() {
                info!("Execution cancelled");
                self.timeline.abort_current_block();
                return Err(EngineError::Cancelled);
            }

            if let Some(max) = self.max_turns
                && self.active_run_turn_count.unwrap_or(0) >= max as usize
            {
                info!(
                    active_run_turn_count = self.active_run_turn_count.unwrap_or(0),
                    total_turn_count = self.turn_count,
                    max_turns = max,
                    "Logical run turn limit reached"
                );
                return Ok(EngineResult::LimitReached);
            }

            let current_turn = self.turn_count;
            if !continuing_stream {
                debug!(turn = current_turn, "Turn start");
                for cb in &self.turn_start_cbs {
                    cb(current_turn);
                }
            }

            // Drain interceptor-side inputs that are meant to land in
            // history (notifications, external events, system reminders).
            // These are committed *before* the per-request clone so they
            // participate in the LLM request below and get persisted by
            // the caller that owns durable history.
            let pending_invocation = self.interceptor_invocation(
                InterceptorPhase::PendingHistoryAppends,
                Some(current_turn),
                None,
                0,
            );
            let pending = self
                .interceptor
                .pending_history_appends(PendingHistoryAppendsContext {
                    invocation: pending_invocation,
                    history: history.entries(),
                })
                .await
                .map_err(|error| {
                    EngineError::from(InterceptorFailure::new(
                        InterceptorPhase::PendingHistoryAppends,
                        error,
                    ))
                })?;
            if !pending.is_empty() {
                self.append_history_items(history, pending, annotate)?;
            }

            // Clone the history into a per-request context. Everything
            // below (prune projection, interceptor hooks) mutates only
            // this clone, so the caller-owned `history` stays intact.
            let mut request_context = history.items_cloned();

            // Binary tool attachments are single-consumption request details. Keep fresh
            // attachments emitted after the latest model output for the immediate follow-up,
            // but stop resending them once a model response has consumed them. Durable history
            // remains untouched and retains the tool summary needed to fetch the file again.
            let projected_attachments =
                crate::prune::project_consumed_attachments(&mut request_context);
            if projected_attachments > 0 {
                debug!(
                    projected_attachments,
                    "Projected consumed tool-result attachments out of request context"
                );
            }

            // Prune projection: if both the config and the savings
            // estimator are configured, drop ToolResult.content from
            // prunable candidates whose estimated savings meet the
            // threshold. Engine does not own usage history itself; the
            // estimator is injected by the layer that does.
            if let (Some(config), Some(token_estimator), Some(savings_estimator)) = (
                &self.prune_config,
                &self.token_estimator,
                &self.savings_estimator,
            ) {
                let token_estimates = token_estimator(&request_context);
                let (candidates, protected_start_index) = crate::prune::evaluate_candidates(
                    &request_context,
                    config.protected_tokens,
                    &token_estimates,
                );
                let evaluation = if candidates.is_empty() {
                    crate::prune::PruneEvaluation {
                        candidate_count: 0,
                        estimated_savings: 0,
                        protected_start_index,
                        decision: crate::prune::PruneDecision::SkippedNoCandidates,
                    }
                } else {
                    let savings = savings_estimator(&request_context, &candidates);
                    if savings >= config.min_savings {
                        let pruned = crate::prune::project(&mut request_context, &candidates);
                        if pruned > 0 {
                            debug!(
                                pruned,
                                estimated_savings_tokens = savings,
                                "Projected old tool-result content out of request context"
                            );
                        }
                        crate::prune::PruneEvaluation {
                            candidate_count: candidates.len(),
                            estimated_savings: savings,
                            protected_start_index,
                            decision: crate::prune::PruneDecision::Fired {
                                pruned_count: pruned,
                            },
                        }
                    } else {
                        crate::prune::PruneEvaluation {
                            candidate_count: candidates.len(),
                            estimated_savings: savings,
                            protected_start_index,
                            decision: crate::prune::PruneDecision::SkippedBelowMinSavings,
                        }
                    }
                };
                if let Some(observer) = &self.prune_observer {
                    observer(&evaluation);
                }
            }

            // Interceptor: pre_llm_request
            let request_invocation = self.interceptor_invocation(
                InterceptorPhase::PreLlmRequest,
                Some(current_turn),
                Some(InterceptorCallId::Llm(self.llm_call_count as u64)),
                0,
            );
            let pre_request_action = self
                .interceptor
                .pre_llm_request(PreLlmRequestContext {
                    invocation: request_invocation,
                    items: &mut request_context,
                    history: history.entries(),
                })
                .await
                .map_err(|error| {
                    EngineError::from(InterceptorFailure::new(
                        InterceptorPhase::PreLlmRequest,
                        error,
                    ))
                })?;
            match pre_request_action {
                PreRequestAction::Cancel(reason) => {
                    info!(reason = %reason, "Aborted by interceptor");
                    for cb in &self.turn_end_cbs {
                        cb(current_turn);
                    }
                    return Err(EngineError::Aborted(reason));
                }
                PreRequestAction::YieldWith(items) => {
                    self.append_history_items(history, items.clone(), annotate)?;
                    request_context.extend(items);
                    info!("Yielded by interceptor after pre-request history append");
                    for cb in &self.turn_end_cbs {
                        cb(current_turn);
                    }
                    return Ok(EngineResult::Yielded);
                }
                PreRequestAction::Yield => {
                    info!("Yielded by interceptor");
                    for cb in &self.turn_end_cbs {
                        cb(current_turn);
                    }
                    return Ok(EngineResult::Yielded);
                }
                PreRequestAction::ContinueWith(items) => {
                    self.append_history_items(history, items.clone(), annotate)?;
                    request_context.extend(items);
                }
                PreRequestAction::Continue => {}
            }

            // LlmCall boundary fires per LLM generation request — today
            // 1:1 with AgentTurn, but retry (`agen-stream-continuation`)
            // will multiply this within a single AgentTurn.
            let current_llm_call = self.llm_call_count;
            for cb in &self.llm_call_start_cbs {
                cb(current_llm_call);
            }

            // Stream LLM response
            self.emit_lifecycle_trace(
                current_turn,
                current_llm_call,
                "build_request_start",
                items_trace_payload(&request_context, tool_definitions.len(), None, false),
            );
            let request = self.build_request(&tool_definitions, &request_context);
            self.emit_lifecycle_trace(
                current_turn,
                current_llm_call,
                "build_request_done",
                self.request_trace_payload(&request),
            );
            let request = self.attach_transport_trace(request, current_turn, current_llm_call);
            let provider_supports_early = self.client.tool_call_completion_support()
                == crate::llm_client::ToolCallCompletionSupport::PerBlock;
            let interceptor_supports_early = self.interceptor.supports_early_tool_dispatch();
            let early_dispatch = self.tool_call_dispatch_mode
                == ToolCallDispatchMode::OnToolCallComplete
                && provider_supports_early
                && interceptor_supports_early;
            // The deferral is a property of the loaded client and dispatch
            // mode, so surface it once when that configuration first takes
            // effect instead of repeating it on every request.
            let deferral_warning = if self.tool_call_dispatch_mode
                == ToolCallDispatchMode::OnToolCallComplete
                && !provider_supports_early
            {
                Some(
                    "tool-call early dispatch deferred until response completion: provider does not expose a trustworthy per-call completion boundary",
                )
            } else if self.tool_call_dispatch_mode == ToolCallDispatchMode::OnToolCallComplete
                && provider_supports_early
                && !interceptor_supports_early
            {
                Some(
                    "tool-call early dispatch deferred until response completion: interceptor requires the whole-response turn-end gate",
                )
            } else {
                None
            };
            let dispatch_configuration = (
                self.tool_call_dispatch_mode,
                provider_supports_early,
                interceptor_supports_early,
            );
            if let Some(warning) = deferral_warning
                && self.early_dispatch_deferred_warned_for != Some(dispatch_configuration)
            {
                self.emit_warning(warning);
            }
            self.early_dispatch_deferred_warned_for = Some(dispatch_configuration);
            if early_dispatch {
                let response_id = format!("assistant-response-{current_turn}-{current_llm_call}");
                self.append_history_items(
                    history,
                    std::iter::once(Item::assistant_response_boundary(response_id)),
                    annotate,
                )?;
            }
            let assistant_start = history.len();
            let StreamResponseOutput {
                completion: stream_outcome,
                mut early_tools,
            } = self
                .stream_response(
                    request,
                    current_turn,
                    current_llm_call,
                    history,
                    annotate,
                    early_dispatch,
                    &mut retry_state,
                )
                .await?;

            for cb in &self.llm_call_end_cbs {
                cb(current_llm_call);
            }
            self.llm_call_count += 1;

            if let StreamCompletion::Interrupted { reason } = stream_outcome {
                if early_tools
                    .as_ref()
                    .is_some_and(|batch| batch.dispatched_any)
                {
                    // Once a side effect may have started, automatic stream
                    // continuation would allow the model to regenerate the same
                    // operation under a fresh call id. Close every owned attempt
                    // and stop this run instead.
                    self.timeline.abort_current_block();
                    self.timeline.flush_usage();
                    let reasoning_items = self.thinking_block_collector.take_collected();
                    let text_blocks = self.text_block_collector.take_collected();
                    let _partial_tool_calls = self.tool_call_collector.take_collected();
                    let assistant_items =
                        self.build_assistant_items(&reasoning_items, &text_blocks, &[]);
                    if !assistant_items.is_empty()
                        && let Err(error) =
                            self.append_history_items(history, assistant_items, annotate)
                    {
                        if let Some(batch) = early_tools.take()
                            && let Err(cleanup_error) = self
                                .drain_early_tool_batch(history, annotate, batch, true, false)
                                .await
                        {
                            return Err(cleanup_error);
                        }
                        return Err(error);
                    }
                    if let Some(batch) = early_tools.take() {
                        self.drain_early_tool_batch(history, annotate, batch, true, false)
                            .await?;
                    }
                    return Err(EngineError::Client(ClientError::Api {
                        status: None,
                        code: Some("early_tool_stream_interrupted".to_string()),
                        message: format!(
                            "LLM stream interrupted after early tool execution started: {reason}"
                        ),
                        retry_after: None,
                    }));
                }
                stream_continuations += 1;
                if stream_continuations > MAX_STREAM_CONTINUATIONS {
                    return Err(EngineError::Client(ClientError::Api {
                        status: None,
                        code: None,
                        message: format!("LLM stream interrupted too many times: {reason}"),
                        retry_after: None,
                    }));
                }

                self.timeline.abort_current_block();
                self.timeline.flush_usage();
                let reasoning_items = self.thinking_block_collector.take_collected();
                let text_blocks = self.text_block_collector.take_collected();
                // Do not recover tool calls from an interrupted stream. A completed
                // tool_use is executable only when the provider finishes the stream.
                let _dropped_tool_calls = self.tool_call_collector.take_collected();
                let assistant_items =
                    self.build_assistant_items(&reasoning_items, &text_blocks, &[]);
                if !assistant_items.is_empty() {
                    self.append_history_items(history, assistant_items, annotate)?;
                }
                self.emit_llm_continuation(
                    current_llm_call,
                    stream_continuations,
                    MAX_STREAM_CONTINUATIONS,
                    &reason,
                );
                continuing_stream = true;
                continue;
            }

            stream_continuations = 0;
            retry_state = StreamRetryState::default();
            continuing_stream = false;

            for cb in &self.turn_end_cbs {
                cb(current_turn);
            }
            self.turn_count += 1;
            *self.active_run_turn_count.get_or_insert(0) += 1;

            // Collect and commit assistant items. Routed through
            // `append_history_items` so observers see each item as it lands.
            let reasoning_items = self.thinking_block_collector.take_collected();
            let text_blocks = self.text_block_collector.take_collected();
            let remaining_collected_calls = self.tool_call_collector.take_collected_with_index();
            let mut remaining_tool_calls = remaining_collected_calls
                .iter()
                .map(|collected| (collected.call_index, collected.call.clone()))
                .collect::<Vec<_>>();
            remaining_tool_calls.sort_by_key(|(call_index, _)| *call_index);
            let remaining_tool_calls = remaining_tool_calls
                .into_iter()
                .map(|(_, call)| call)
                .collect::<Vec<_>>();
            let assistant_items = self.build_assistant_items(
                &reasoning_items,
                &text_blocks,
                if early_dispatch {
                    &[]
                } else {
                    &remaining_tool_calls
                },
            );
            if let Err(error) = self.append_history_items(history, assistant_items, annotate) {
                if let Some(batch) = early_tools.take()
                    && let Err(cleanup_error) = self
                        .drain_early_tool_batch(history, annotate, batch, true, false)
                        .await
                {
                    return Err(cleanup_error);
                }
                return Err(error);
            }

            if early_dispatch && !remaining_tool_calls.is_empty() {
                if early_tools.is_none() {
                    let batch_id = format!("tool-batch-{}", self.tool_execution_batch_count);
                    self.tool_execution_batch_count += 1;
                    early_tools = Some(EarlyToolExecutionBatch::new(batch_id, current_turn));
                }
                let admission = self
                    .admit_early_tool_calls(
                        history,
                        annotate,
                        early_tools.as_mut().expect("batch initialized"),
                        remaining_collected_calls,
                    )
                    .await;
                let admission = match admission {
                    Ok(admission) => admission,
                    Err(error) => {
                        if let Some(batch) = early_tools.take()
                            && let Err(cleanup_error) = self
                                .drain_early_tool_batch(history, annotate, batch, true, false)
                                .await
                        {
                            return Err(cleanup_error);
                        }
                        return Err(error);
                    }
                };
                if admission == EarlyToolAdmission::Pause {
                    if let Some(batch) = early_tools.take() {
                        self.drain_early_tool_batch(history, annotate, batch, false, true)
                            .await?;
                    }
                    return Ok(EngineResult::Paused);
                }
                if let Some(batch) = early_tools.as_mut()
                    && let Err(error) = self
                        .commit_early_synthetic_results(history, annotate, batch)
                        .await
                {
                    if let Some(mut batch) = early_tools.take() {
                        let cleanup_error = self
                            .cancel_and_terminalize_early_batch(history, annotate, &mut batch)
                            .await;
                        return Err(cleanup_error.unwrap_or(error));
                    }
                    return Err(error);
                }
            }
            let mut tool_calls = early_tools
                .as_ref()
                .map(|batch| {
                    let mut calls = batch.calls.clone();
                    calls.sort_by_key(|(call_index, _)| *call_index);
                    calls.into_iter().map(|(_, call)| call).collect()
                })
                .unwrap_or_default();
            if !early_dispatch {
                tool_calls = remaining_tool_calls;
            }

            let assistant_invocation = self.interceptor_invocation(
                InterceptorPhase::AssistantTurnEnd,
                Some(current_turn),
                Some(InterceptorCallId::Llm(
                    self.llm_call_count.saturating_sub(1) as u64,
                )),
                0,
            );
            let assistant_turn_action = await_tool_policy(
                self.interceptor
                    .on_assistant_turn_end(AssistantTurnEndContext {
                        invocation: assistant_invocation,
                        assistant_entries: &history.entries()[assistant_start..],
                        history: history.entries(),
                        tool_calls: &tool_calls,
                    }),
                InterceptorPhase::AssistantTurnEnd,
                &mut self.cancel_rx,
                &mut self.pause_rx,
            )
            .await;
            let assistant_turn_action = match assistant_turn_action {
                Ok(action) => action,
                Err(EngineError::PauseRequested) => {
                    if let Some(batch) = early_tools.take() {
                        self.drain_early_tool_batch(history, annotate, batch, false, true)
                            .await?;
                    }
                    return Ok(EngineResult::Paused);
                }
                Err(error) => {
                    if let Some(batch) = early_tools.take()
                        && let Err(cleanup_error) = self
                            .drain_early_tool_batch(history, annotate, batch, true, false)
                            .await
                    {
                        return Err(cleanup_error);
                    }
                    return Err(error);
                }
            };
            match assistant_turn_action {
                TurnEndAction::Finish if tool_calls.is_empty() => {
                    return Ok(EngineResult::Finished);
                }
                TurnEndAction::Finish => {}
                TurnEndAction::ContinueWithMessages(additional) => {
                    if let Err(error) = self.append_history_items(history, additional, annotate) {
                        if let Some(batch) = early_tools.take()
                            && let Err(cleanup_error) = self
                                .drain_early_tool_batch(history, annotate, batch, true, false)
                                .await
                        {
                            return Err(cleanup_error);
                        }
                        return Err(error);
                    }
                    if tool_calls.is_empty() {
                        continue;
                    }
                }
                TurnEndAction::Pause => {
                    if let Some(batch) = early_tools.take() {
                        self.drain_early_tool_batch(history, annotate, batch, false, true)
                            .await?;
                    }
                    return Ok(EngineResult::Paused);
                }
            }

            if let Some(batch) = early_tools.take() {
                if self
                    .drain_early_tool_batch(history, annotate, batch, false, false)
                    .await?
                    == ToolExecutionResult::Paused
                {
                    return Ok(EngineResult::Paused);
                }
                continue;
            }

            if let Some(result) = self
                .execute_and_commit_tools(history, annotate, tool_calls)
                .await?
            {
                return Ok(result);
            }
        }
    }

    async fn open_stream_with_retry(
        &mut self,
        request: Request,
        turn: usize,
        llm_call: usize,
        retry: &mut StreamRetryState,
    ) -> Result<ResponseStream, EngineError> {
        retry.started.get_or_insert_with(Instant::now);

        loop {
            let attempt = retry.failed_attempts + 1;
            self.emit_lifecycle_trace(
                turn,
                llm_call,
                "stream_open_start",
                json!({
                    "attempt": attempt,
                    "request": self.request_trace_payload(&request),
                }),
            );
            let stream_started = Instant::now();
            let stream_result = tokio::select! {
                stream_result = self.client.stream(request.clone()) => stream_result,
                pause = self.pause_rx.recv() => {
                    if pause.is_some() {
                        info!("Paused before stream started");
                    }
                    self.timeline.abort_current_block();
                    return Err(EngineError::PauseRequested);
                }
                cancel = self.cancel_rx.recv() => {
                    if cancel.is_some() {
                        info!("Cancelled before stream started");
                    }
                    self.emit_lifecycle_trace(
                        turn,
                        llm_call,
                        "stream_open_cancelled",
                        json!({
                            "attempt": attempt,
                            "elapsed_ms": stream_started.elapsed().as_millis() as u64,
                        }),
                    );
                    self.timeline.abort_current_block();
                    return Err(EngineError::Cancelled);
                }
            };

            let err = match stream_result {
                Ok(stream) => {
                    self.emit_lifecycle_trace(
                        turn,
                        llm_call,
                        "stream_open_success",
                        json!({
                            "attempt": attempt,
                            "elapsed_ms": stream_started.elapsed().as_millis() as u64,
                        }),
                    );
                    let first_event_result = tokio::select! {
                        first_event = wait_for_first_stream_event(stream, DEFAULT_FIRST_STREAM_EVENT_TIMEOUT) => first_event,
                        pause = self.pause_rx.recv() => {
                            if pause.is_some() {
                                info!("Paused before first stream event");
                            }
                            self.timeline.abort_current_block();
                            return Err(EngineError::PauseRequested);
                        }
                        cancel = self.cancel_rx.recv() => {
                            if cancel.is_some() {
                                info!("Cancelled before first stream event");
                            }
                            self.emit_lifecycle_trace(
                                turn,
                                llm_call,
                                "stream_first_event_cancelled",
                                json!({
                                    "attempt": attempt,
                                    "elapsed_ms": stream_started.elapsed().as_millis() as u64,
                                }),
                            );
                            self.timeline.abort_current_block();
                            return Err(EngineError::Cancelled);
                        }
                    };
                    match first_event_result {
                        Ok(FirstStreamEvent::Ready(stream)) => return Ok(stream),
                        Ok(FirstStreamEvent::Empty(stream)) => return Ok(stream),
                        Err(err) => {
                            self.emit_lifecycle_trace(
                                turn,
                                llm_call,
                                "stream_first_event_error",
                                json!({
                                    "attempt": attempt,
                                    "elapsed_ms": stream_started.elapsed().as_millis() as u64,
                                    "retryable": is_retryable(&err),
                                    "error": err.to_string(),
                                }),
                            );
                            err
                        }
                    }
                }
                Err(err) => {
                    self.emit_lifecycle_trace(
                        turn,
                        llm_call,
                        "stream_open_error",
                        json!({
                            "attempt": attempt,
                            "elapsed_ms": stream_started.elapsed().as_millis() as u64,
                            "retryable": is_retryable(&err),
                            "status": err.status(),
                            "error": err.to_string(),
                        }),
                    );
                    err
                }
            };

            if !is_retryable(&err) {
                return Err(EngineError::Client(err));
            }
            self.wait_for_stream_retry(err, llm_call, retry).await?;
        }
    }

    // Callers establish the failure classification and replay safety before
    // waiting. Exhaustion retains the provider diagnostic, without a new request.
    async fn wait_for_stream_retry(
        &mut self,
        error: ClientError,
        llm_call: usize,
        retry: &mut StreamRetryState,
    ) -> Result<(), EngineError> {
        let policy = &self.retry_policy;
        let failed_attempt = retry.failed_attempts + 1;
        let wait = error
            .retry_after()
            .unwrap_or_else(|| policy.backoff(retry.failed_attempts));
        let elapsed = retry.started.get_or_insert_with(Instant::now).elapsed();
        if failed_attempt >= policy.max_attempts
            || elapsed.saturating_add(wait) > policy.total_timeout
        {
            return Err(EngineError::Client(error));
        }
        warn!(error = %error, failed_attempt, wait_ms = wait.as_millis() as u64,
            "transient LLM request error, retrying");
        let notice = LlmRetryNotice {
            failed_attempt,
            max_attempts: policy.max_attempts,
            wait,
            elapsed,
            status: error.status(),
            error: error.to_string(),
        };
        for cb in &self.llm_retry_cbs {
            cb(llm_call, &notice);
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            pause = self.pause_rx.recv() => {
                if pause.is_some() {
                    info!("Paused during LLM retry backoff");
                }
                self.timeline.abort_current_block();
                return Err(EngineError::PauseRequested);
            }
            cancel = self.cancel_rx.recv() => {
                if cancel.is_some() {
                    info!("Cancelled during LLM retry backoff");
                }
                self.timeline.abort_current_block();
                return Err(EngineError::Cancelled);
            }
        }
        retry.failed_attempts = failed_attempt;
        Ok(())
    }

    /// Correct one candidate actually sent in the rejected request. Commit the
    /// durable correction before changing either in-memory projection or retrying.
    fn recover_rejected_image(
        &self,
        history: &mut History<A>,
        request: &mut Request,
    ) -> Result<bool, EngineError> {
        let Some((history_index, request_index)) =
            crate::image_recovery::largest_candidate(history, request)
        else {
            return Ok(false);
        };
        let entry = &history.entries()[history_index];
        let replacement = crate::image_recovery::rejected_result(&entry.item);
        if let Some(commit) = &self.image_rejection_handler {
            commit(entry, &replacement).map_err(EngineError::HistoryAppend)?;
        }
        history.entries_mut()[history_index].item = replacement.clone();
        // Retain the original request's prune/interceptor decisions.
        request.items[request_index] = replacement;
        self.emit_warning(crate::image_recovery::REJECTION_MESSAGE);
        Ok(true)
    }

    /// Opening a corrected request can itself yield an HTTP image rejection.
    /// Each successful correction removes one candidate, bounding this loop.
    async fn open_stream_with_image_recovery(
        &mut self,
        request: &mut Request,
        turn: usize,
        llm_call: usize,
        history: &mut History<A>,
        retry: &mut StreamRetryState,
    ) -> Result<ResponseStream, EngineError> {
        loop {
            match self
                .open_stream_with_retry(request.clone(), turn, llm_call, retry)
                .await
            {
                Ok(stream) => return Ok(stream),
                Err(EngineError::Client(error)) if error.is_image_size_rejection() => {
                    if !self.recover_rejected_image(history, request)? {
                        return Err(EngineError::Client(error));
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Open a stream, dispatch all events to the timeline, handle cancellation.
    async fn stream_response(
        &mut self,
        request: Request,
        turn: usize,
        llm_call: usize,
        history: &mut History<A>,
        annotate: &mut impl FnMut(&Item) -> Result<A, String>,
        early_dispatch: bool,
        retry: &mut StreamRetryState,
    ) -> Result<StreamResponseOutput, EngineError> {
        debug!(
            item_count = request.items.len(),
            tool_count = request.tools.len(),
            has_system = request.system_prompt.is_some(),
            "Sending request to LLM"
        );

        let mut request = request;
        let stream = self
            .open_stream_with_image_recovery(&mut request, turn, llm_call, history, retry)
            .await?;
        self.tool_call_collector.begin_response();
        let mut stream = ResponseStreamPump::start(stream);
        let mut early_tools: Option<EarlyToolExecutionBatch> = None;
        let mut response_completed = false;
        let mut response_progress = false;

        let mut event_count: usize = 0;
        loop {
            tokio::select! {
                event_result = stream.recv() => {
                    match event_result {
                        Some(result) => {
                            match &result {
                                Ok(event) => {
                                    trace!(event = ?event, "Received event");
                                    event_count += 1;
                                }
                                Err(e) => {
                                    warn!(error = %e, "Stream error");
                                }
                            }
                            let event = match result {
                                Ok(event) => event,
                                Err(err) => {
                                    // Emit even partial usage for billing accounting.
                                    self.timeline.flush_usage();
                                    return Ok(StreamResponseOutput {
                                        completion: StreamCompletion::Interrupted {
                                            reason: err.to_string(),
                                        },
                                        early_tools,
                                    });
                                }
                            };
                            if event_count == 1 {
                                self.emit_lifecycle_trace(
                                    turn,
                                    llm_call,
                                    "stream_first_event",
                                    json!({}),
                                );
                            }
                            self.emit_stream_event(turn, llm_call, &event);
                            // Only pre-output provider rejection can safely replay the
                            // original request. Even an empty block start closes this
                            // window, before collectors or early tool admission run.
                            // Unknown events are conservatively not replayable either.
                            match &event {
                                Event::Ping(_) | Event::Usage(_) | Event::Error(_) => {}
                                Event::Status(StatusEvent {
                                    status: crate::llm_client::event::ResponseStatus::Started,
                                }) => {}
                                _ => response_progress = true,
                            }
                            if let Event::Error(error) = &event {
                                if let Some(advice) = error.retry
                                    && !response_completed
                                    && !early_tools.as_ref().is_some_and(|batch| batch.dispatched_any)
                                {
                                    let error = ClientError::Api {
                                        status: None,
                                        code: error.code.clone(),
                                        message: error.message.clone(),
                                        retry_after: advice.retry_after,
                                    };
                                    let reason = error.to_string();
                                    // No tool has run. Replay before output, otherwise
                                    // retain partial output via the existing continuation
                                    // path; never regenerate executed side effects.
                                    drop(stream);
                                    self.timeline.abort_current_block();
                                    self.timeline.flush_usage();
                                    self.wait_for_stream_retry(error, llm_call, retry).await?;
                                    if response_progress {
                                        return Ok(StreamResponseOutput {
                                            completion: StreamCompletion::Interrupted { reason },
                                            early_tools,
                                        });
                                    }
                                    stream = ResponseStreamPump::start(self.open_stream_with_image_recovery(
                                        &mut request, turn, llm_call, history, retry,
                                    ).await?);
                                    self.tool_call_collector.begin_response();
                                    event_count = 0;
                                    continue;
                                }
                                if !response_progress && error.is_image_size_rejection() {
                                    self.timeline.flush_usage();
                                    if self.recover_rejected_image(history, &mut request)? {
                                        // Drop the old pump (including queued failed status)
                                        // before opening the corrected request. No collector or
                                        // tool state exists for this pre-output attempt.
                                        drop(stream);
                                        stream = ResponseStreamPump::start(self.open_stream_with_image_recovery(
                                            &mut request, turn, llm_call, history, retry,
                                        ).await?);
                                        self.tool_call_collector.begin_response();
                                        event_count = 0;
                                        continue;
                                    }
                                }
                            }
                            if matches!(
                                &event,
                                Event::Status(StatusEvent {
                                    status: crate::llm_client::event::ResponseStatus::Completed,
                                })
                            ) {
                                response_completed = true;
                            }
                            self.timeline.dispatch(&event);
                            if early_dispatch {
                                let collected = self.tool_call_collector.take_collected_with_index();
                                if !collected.is_empty() {
                                    if early_tools.is_none() {
                                        let batch_id = format!(
                                            "tool-batch-{}",
                                            self.tool_execution_batch_count
                                        );
                                        self.tool_execution_batch_count += 1;
                                        early_tools =
                                            Some(EarlyToolExecutionBatch::new(batch_id, turn));
                                    }
                                    let fresh_calls = {
                                        let batch = early_tools.as_ref().expect("batch initialized");
                                        collected
                                            .into_iter()
                                            .filter(|collected| {
                                                !batch.seen_call_ids.contains(&collected.call.id)
                                            })
                                            .collect::<Vec<_>>()
                                    };
                                    if !fresh_calls.is_empty() {
                                        // Commit every completed reasoning/text block observed so
                                        // far. Admission durably commits each ToolCall with its
                                        // started/not-started state immediately before ownership
                                        // can transfer to a provider.
                                        let reasoning =
                                            self.thinking_block_collector.take_collected();
                                        let text = self.text_block_collector.take_collected();
                                        let assistant_items = self.build_assistant_items(
                                            &reasoning,
                                            &text,
                                            &[],
                                        );
                                        if let Err(error) = self.append_history_items(
                                            history,
                                            assistant_items,
                                            annotate,
                                        ) {
                                            if let Some(mut batch) = early_tools.take() {
                                                let _ = self
                                                    .cancel_and_terminalize_early_batch(
                                                        history,
                                                        annotate,
                                                        &mut batch,
                                                    )
                                                    .await;
                                            }
                                            return Err(error);
                                        }
                                        let admission = {
                                            let batch =
                                                early_tools.as_mut().expect("batch initialized");
                                            self.admit_early_tool_calls(
                                                history,
                                                annotate,
                                                batch,
                                                fresh_calls,
                                            )
                                            .await
                                        };
                                        match admission {
                                            Ok(EarlyToolAdmission::Continue) => {
                                                let batch = early_tools
                                                    .as_mut()
                                                    .expect("batch initialized");
                                                if let Err(error) = self
                                                    .commit_early_synthetic_results(
                                                        history,
                                                        annotate,
                                                        batch,
                                                    )
                                                    .await
                                                {
                                                    if let Some(mut batch) = early_tools.take() {
                                                        let cleanup_error = self
                                                            .cancel_and_terminalize_early_batch(
                                                                history,
                                                                annotate,
                                                                &mut batch,
                                                            )
                                                            .await;
                                                        return Err(cleanup_error.unwrap_or(error));
                                                    }
                                                    return Err(error);
                                                }
                                            }
                                            Ok(EarlyToolAdmission::Pause) => {
                                                self.timeline.abort_current_block();
                                                self.timeline.flush_usage();
                                                if let Some(batch) = early_tools.take() {
                                                    self.drain_early_tool_batch(
                                                        history,
                                                        annotate,
                                                        batch,
                                                        false,
                                                        true,
                                                    )
                                                    .await?;
                                                }
                                                return Err(EngineError::PauseRequested);
                                            }
                                            Err(error) => {
                                                self.timeline.abort_current_block();
                                                self.timeline.flush_usage();
                                                if let Some(mut batch) = early_tools.take() {
                                                    let cleanup_error = self
                                                        .cancel_and_terminalize_early_batch(
                                                            history,
                                                            annotate,
                                                            &mut batch,
                                                        )
                                                        .await;
                                                    return Err(cleanup_error.unwrap_or(error));
                                                }
                                                return Err(error);
                                            }
                                        }
                                    }
                                }
                            }
                            if let Event::Error(err) = &event {
                                self.timeline.abort_current_block();
                                self.timeline.flush_usage();
                                if let Some(mut batch) = early_tools.take() {
                                    if let Some(error) = self
                                        .cancel_and_terminalize_early_batch(
                                            history,
                                            annotate,
                                            &mut batch,
                                        )
                                        .await
                                    {
                                        return Err(error);
                                    }
                                }
                                return Err(EngineError::Client(ClientError::Api {
                                    status: None,
                                    code: err.code.clone(),
                                    message: err.message.clone(),
                                    retry_after: None,
                                }));
                            }
                        }
                        None if !early_dispatch || response_completed => break,
                        None => {
                            // Providers that support only response-complete tool calls use
                            // stream EOF as their established completion boundary. Early
                            // dispatch is never enabled for them. Once per-block dispatch is
                            // active, however, transport EOF alone cannot prove that the
                            // assistant response completed after a side effect may have begun.
                            // Require the provider's explicit terminal status in that mode.
                            self.timeline.flush_usage();
                            return Ok(StreamResponseOutput {
                                completion: StreamCompletion::Interrupted {
                                    reason: "LLM stream ended before provider completion status"
                                        .to_string(),
                                },
                                early_tools,
                            });
                        }
                    }
                }
                terminal = async {
                    early_tools
                        .as_mut()
                        .expect("terminal branch requires early batch")
                        .futures
                        .next()
                        .await
                }, if early_tools.as_ref().is_some_and(|batch| !batch.futures.is_empty()) => {
                    let (attempt_id, result) =
                        terminal.expect("non-empty early terminal queue returns a result");
                    let commit = {
                        let batch = early_tools.as_mut().expect("batch initialized");
                        self.finalize_and_commit_tool_result(
                            history,
                            annotate,
                            result,
                            Some(&attempt_id),
                            batch.turn_id,
                            PostToolPolicyWait::Interruptible,
                            &batch.call_info_map,
                            &mut batch.attempt_fence,
                            &mut batch.terminal_call_ids,
                        )
                        .await
                    };
                    if let Err(error) = commit {
                        self.timeline.abort_current_block();
                        self.timeline.flush_usage();
                        if let Some(mut batch) = early_tools.take() {
                            let cleanup_error = self
                                .cancel_and_terminalize_early_batch(
                                    history,
                                    annotate,
                                    &mut batch,
                                )
                                .await;
                            return Err(cleanup_error.unwrap_or(error));
                        }
                        return Err(error);
                    }
                }
                pause = self.pause_rx.recv() => {
                    if pause.is_some() {
                        info!("Paused during response stream");
                    }
                    self.timeline.abort_current_block();
                    // Preserve any UsageEvent already received for billing, but
                    // do not treat this paused request as a normal completion.
                    self.timeline.flush_usage();
                    if let Some(batch) = early_tools.take() {
                        self.drain_early_tool_batch(history, annotate, batch, false, true)
                            .await?;
                    }
                    return Err(EngineError::PauseRequested);
                }
                cancel = self.cancel_rx.recv() => {
                    if cancel.is_some() {
                        info!("Stream cancelled");
                    }
                    self.timeline.abort_current_block();
                    self.timeline.flush_usage();
                    if let Some(mut batch) = early_tools.take() {
                        if let Some(error) = self
                            .cancel_and_terminalize_early_batch(history, annotate, &mut batch)
                            .await
                        {
                            return Err(error);
                        }
                    }
                    return Err(EngineError::Cancelled);
                }
            }
        }
        // Emit aggregated usage once when the stream completes.
        self.timeline.flush_usage();
        debug!(event_count = event_count, "Stream completed");
        Ok(StreamResponseOutput {
            completion: StreamCompletion::Complete,
            early_tools,
        })
    }

    /// Execute tools and push results to history.
    /// Returns `Some(result)` if execution should stop (Paused),
    /// `None` if the turn loop should continue.
    async fn execute_and_commit_tools(
        &mut self,
        history: &mut History<A>,
        annotate: &mut impl FnMut(&Item) -> Result<A, String>,
        tool_calls: Vec<ToolCall>,
    ) -> Result<Option<EngineResult>, EngineError> {
        match self.execute_tools(history, annotate, tool_calls).await {
            Ok(ToolExecutionResult::Paused) => Ok(Some(EngineResult::Paused)),
            Ok(ToolExecutionResult::Completed) => Ok(None),
            Err(err) => Err(err),
        }
    }
}

impl<C: LlmClient, A: Send + Sync> Engine<C, Mutable, A> {
    /// Validate a candidate without changing this engine or caller-owned history.
    ///
    /// The host decides whether configuration actually changed, serializes this
    /// check with history/tool changes, and commits its durable switch record
    /// before calling [`replace_client`](Self::replace_client). No model request
    /// is sent. Provider-bound reasoning ([`Item::is_opaque_or_signed_reasoning`])
    /// belongs to the current client and cannot cross model identities, so it is
    /// excluded from the candidate request; the host drops the same items from
    /// its in-memory history when the switch applies. Unsigned reasoning text
    /// remains and is accepted only when the candidate preserves it.
    /// Deferred tools must be materialized before validation so their schemas
    /// participate in capability and context checks.
    pub fn validate_client_change(&self, client: &C, history: &History<A>) -> Result<(), String> {
        if self.tool_server.has_pending() {
            return Err("materialize deferred tools before model-change validation".into());
        }
        let definitions = self.tool_server.tool_definitions_sorted();
        let items: Vec<Item> = history
            .items()
            .filter(|item| !item.is_opaque_or_signed_reasoning())
            .cloned()
            .collect();
        let request = self.build_request(&definitions, &items);
        client.validate_request_for_client_change(&request)
    }

    /// Adopt a prepared client after the host's durable boundary has committed.
    ///
    /// The caller must first validate this client against unchanged history and
    /// tool definitions (provider-bound reasoning excluded; the host drops
    /// those items when the switch applies). This operation is infallible and does not reset an
    /// interrupted run's budget, tool ownership, callbacks, or history. Provider
    /// completion capabilities are read from the new client on every request.
    ///
    /// Old-model token/savings estimators and prefix anchors are invalidated.
    /// The host owns usage records and model context settings outside the engine;
    /// reinstall estimators using [`set_token_estimator`](Self::set_token_estimator)
    /// and [`set_savings_estimator`](Self::set_savings_estimator) with new-model
    /// measurements only. Prune policy and the conversation cache key are retained.
    pub fn replace_client(&mut self, client: C) {
        self.client = client;
        self.token_estimator = None;
        self.savings_estimator = None;
        self.cache_anchor = None;
        // A newly loaded client re-arms the early-dispatch deferral
        // warning so it surfaces once for the new configuration.
        self.early_dispatch_deferred_warned_for = None;
    }

    /// Create a new annotated Engine (in Mutable state).
    pub fn new_annotated(client: C) -> Self {
        let text_block_collector = TextBlockCollector::new();
        let tool_call_collector = ToolCallCollector::new();
        let thinking_block_collector = ThinkingBlockCollector::new();
        let mut timeline = Timeline::new();
        let (cancel_tx, cancel_rx) = mpsc::channel(1);
        let (pause_tx, pause_rx) = mpsc::channel(1);

        // Register collectors with Timeline
        timeline.on_text_block(text_block_collector.clone());
        timeline.on_tool_use_block(tool_call_collector.clone());
        timeline.on_thinking_block(thinking_block_collector.clone());

        Self {
            client,
            retry_policy: RetryPolicy::default(),
            timeline,
            text_block_collector,
            tool_call_collector,
            thinking_block_collector,
            tool_server: ToolServer::new().handle(),
            interceptor: Box::new(DefaultInterceptor),
            system_prompt: None,
            locked_prefix_len: 0,
            turn_count: 0,
            active_run_turn_count: None,
            active_run_id: None,
            next_run_id: 1,
            interceptor_invocation_count: 0,
            last_run_exit_observer_failure: None,
            llm_call_count: 0,
            tool_execution_batch_count: 0,
            max_turns: None,
            tool_call_dispatch_mode: ToolCallDispatchMode::default(),
            early_dispatch_deferred_warned_for: None,
            tool_execution_policy: ToolExecutionPolicy::default(),
            turn_start_cbs: Vec::new(),
            turn_end_cbs: Vec::new(),
            llm_call_start_cbs: Vec::new(),
            llm_call_end_cbs: Vec::new(),
            llm_retry_cbs: Vec::new(),
            llm_continuation_cbs: Vec::new(),
            stream_event_cbs: Vec::new(),
            lifecycle_trace_cbs: Vec::new(),
            warning_cbs: Vec::new(),
            tool_result_cbs: Vec::new(),
            history_append_cbs: Vec::new(),
            image_rejection_handler: None,
            request_config: RequestConfig::default(),
            cancel_tx,
            cancel_rx,
            pause_tx,
            pause_rx,
            tool_output_limits: None,
            prune_config: None,
            token_estimator: None,
            savings_estimator: None,
            prune_observer: None,
            cache_anchor: None,
            cache_key: None,
            _state: PhantomData,
        }
    }

    /// Register a tool factory for deferred initialization.
    ///
    /// The factory is queued and executed at the next `run()` or `resume()` call.
    /// Duplicate name detection occurs when pending tools are flushed before that call.
    pub fn register_tool(&mut self, factory: EngineToolDefinition) {
        self.tool_server.register_tool(factory);
    }

    /// Register multiple tool factories for deferred initialization.
    pub fn register_tools(&mut self, factories: impl IntoIterator<Item = EngineToolDefinition>) {
        self.tool_server.register_tools(factories);
    }

    /// Set system prompt (builder pattern)
    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = Some(prompt.into());
        self
    }

    /// Set system prompt (mutable reference version)
    pub fn set_system_prompt(&mut self, prompt: impl Into<String>) {
        self.system_prompt = Some(prompt.into());
    }

    /// Install byte-size caps for tool execution `content`.
    ///
    /// Passing `None` (the default) disables truncation. Callers translate
    /// their own configuration into a concrete [`ToolOutputLimits`] and
    /// install it here.
    pub fn set_tool_output_limits(&mut self, limits: Option<ToolOutputLimits>) {
        self.tool_output_limits = limits;
    }

    /// Set maximum tokens (builder pattern)
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let engine = Engine::new(client)
    ///     .system_prompt("You are a helpful assistant.")
    ///     .max_tokens(4096);
    /// ```
    pub fn max_tokens(mut self, max_tokens: u32) -> Self {
        self.request_config.max_tokens = Some(max_tokens);
        self
    }

    /// Set temperature (builder pattern)
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let engine = Engine::new(client)
    ///     .temperature(0.7);
    /// ```
    pub fn temperature(mut self, temperature: f32) -> Self {
        self.request_config.temperature = Some(temperature);
        self
    }

    /// Set top_p (builder pattern)
    pub fn top_p(mut self, top_p: f32) -> Self {
        self.request_config.top_p = Some(top_p);
        self
    }

    /// Set top_k (builder pattern)
    pub fn top_k(mut self, top_k: u32) -> Self {
        self.request_config.top_k = Some(top_k);
        self
    }

    /// Add stop sequence (builder pattern)
    pub fn stop_sequence(mut self, sequence: impl Into<String>) -> Self {
        self.request_config.stop_sequences.push(sequence.into());
        self
    }

    /// Set request configuration at once (builder pattern)
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let config = RequestConfig::new()
    ///     .with_max_tokens(4096)
    ///     .with_temperature(0.7);
    ///
    /// let engine = Engine::new(client)
    ///     .system_prompt("...")
    ///     .with_config(config);
    /// ```
    pub fn with_config(mut self, config: RequestConfig) -> Self {
        self.request_config = config;
        self
    }

    /// Set the retry policy used when opening an LLM response stream.
    pub fn with_retry_policy(mut self, retry_policy: RetryPolicy) -> Self {
        self.retry_policy = retry_policy;
        self
    }

    /// Validate current configuration against the provider
    ///
    /// Returns an error if there are unsupported settings.
    /// Call at the end of the chain to detect configuration issues early.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// let engine = Engine::new(client)
    ///     .temperature(0.7)
    ///     .top_k(40)
    ///     .validate()?;  // Error if using OpenAI since top_k is not supported
    /// ```
    ///
    /// # Returns
    /// * `Ok(Self)` - Validation successful
    /// * `Err(EngineError::ConfigWarnings)` - Has unsupported settings
    pub fn validate(self) -> Result<Self, EngineError> {
        let warnings = self.client.validate_config(&self.request_config);
        if warnings.is_empty() {
            Ok(self)
        } else {
            Err(EngineError::ConfigWarnings(warnings))
        }
    }

    /// Replace caller-owned history during restore/rebuild without emitting append callbacks.
    ///
    /// This is not a history-growth API. Live append paths must use
    /// [`append_history_with`](Self::append_history_with) so observers and the
    /// trusted annotation callback see every inserted item.
    pub fn replace_history_entries(
        &mut self,
        history: &mut History<A>,
        entries: Vec<HistoryEntry<A>>,
    ) -> Vec<HistoryEntry<A>> {
        history.replace_entries(entries)
    }

    /// Append items to caller-owned history after every observer and the trusted
    /// annotation callback accepts the item.
    pub fn append_history_with(
        &mut self,
        history: &mut History<A>,
        items: impl IntoIterator<Item = Item>,
        annotate: &mut impl FnMut(&Item) -> Result<A, String>,
    ) -> Result<(), EngineError> {
        self.append_history_items(history, items, annotate)
    }

    /// Truncate caller-owned history without emitting append callbacks.
    pub fn truncate_history(&mut self, history: &mut History<A>, len: usize) {
        history.truncate(len);
    }

    /// Clear caller-owned history.
    pub fn clear_history(&mut self, history: &mut History<A>) {
        history.clear();
    }

    /// Set the turn count (for session restoration)
    pub fn set_turn_count(&mut self, count: usize) {
        self.turn_count = count;
    }

    /// Set the maximum number of turns. None means unlimited.
    pub fn set_max_turns(&mut self, max_turns: Option<u32>) {
        self.max_turns = max_turns;
    }

    /// Select when provider-confirmed tool calls may begin execution.
    pub fn set_tool_call_dispatch_mode(&mut self, mode: ToolCallDispatchMode) {
        self.tool_call_dispatch_mode = mode;
    }

    pub fn tool_call_dispatch_mode(&self) -> ToolCallDispatchMode {
        self.tool_call_dispatch_mode
    }

    /// Apply configuration.
    pub fn config(mut self, config: EngineConfig) -> Self {
        self.tool_call_dispatch_mode = config.tool_call_dispatch;
        self
    }

    /// Run the engine with one user input, appending to caller-owned history.
    ///
    /// The trusted `annotate` callback is invoked after append observers and before
    /// each new item becomes live in `history`. Providers, token counters, pruners,
    /// and interceptors receive only the `Item` projection.
    pub async fn run_with_annotation(
        self,
        history: &mut History<A>,
        user_input: impl Into<String>,
        annotate: &mut impl FnMut(&Item) -> Result<A, String>,
    ) -> EngineRunOutput<C, A> {
        let mut locked = self.lock(history);
        let result = locked
            .run_with_annotation(history, user_input, annotate)
            .await;
        EngineRunOutput {
            engine: locked,
            result,
        }
    }

    /// Resume from Paused, consuming self and transitioning to Locked.
    ///
    /// Used after `unlock()` → edit → resume.
    pub async fn resume_with_annotation(
        self,
        history: &mut History<A>,
        annotate: &mut impl FnMut(&Item) -> Result<A, String>,
    ) -> EngineRunOutput<C, A> {
        let mut locked = self.lock(history);
        let result = locked.resume_with_annotation(history, annotate).await;
        EngineRunOutput {
            engine: locked,
            result,
        }
    }

    /// Finalizes configuration and transitions to Locked.
    ///
    /// Flushes pending tool factories and records the current history length as the
    /// prefix boundary. External History mutations remain possible, so the caller
    /// is also responsible for preserving the prefix. This transition changes the
    /// type state; it does not persist history.
    ///
    /// # Panics
    ///
    /// Panics if pending tool factories produce duplicate names.
    pub fn lock(self, history: &History<A>) -> Engine<C, Locked, A> {
        self.tool_server.flush_pending();
        let locked_prefix_len = history.len();
        Engine {
            client: self.client,
            retry_policy: self.retry_policy,
            timeline: self.timeline,
            text_block_collector: self.text_block_collector,
            tool_call_collector: self.tool_call_collector,
            thinking_block_collector: self.thinking_block_collector,
            tool_server: self.tool_server,
            interceptor: self.interceptor,
            system_prompt: self.system_prompt,
            locked_prefix_len,
            turn_count: self.turn_count,
            active_run_turn_count: self.active_run_turn_count,
            active_run_id: self.active_run_id,
            next_run_id: self.next_run_id,
            interceptor_invocation_count: self.interceptor_invocation_count,
            last_run_exit_observer_failure: self.last_run_exit_observer_failure,
            llm_call_count: self.llm_call_count,
            tool_execution_batch_count: self.tool_execution_batch_count,
            max_turns: self.max_turns,
            tool_call_dispatch_mode: self.tool_call_dispatch_mode,
            early_dispatch_deferred_warned_for: self.early_dispatch_deferred_warned_for,
            tool_execution_policy: self.tool_execution_policy,
            turn_start_cbs: self.turn_start_cbs,
            turn_end_cbs: self.turn_end_cbs,
            llm_call_start_cbs: self.llm_call_start_cbs,
            llm_call_end_cbs: self.llm_call_end_cbs,
            llm_retry_cbs: self.llm_retry_cbs,
            llm_continuation_cbs: self.llm_continuation_cbs,
            stream_event_cbs: self.stream_event_cbs,
            lifecycle_trace_cbs: self.lifecycle_trace_cbs,
            warning_cbs: self.warning_cbs,
            tool_result_cbs: self.tool_result_cbs,
            history_append_cbs: self.history_append_cbs,
            image_rejection_handler: self.image_rejection_handler,
            request_config: self.request_config,

            cancel_tx: self.cancel_tx,
            cancel_rx: self.cancel_rx,
            pause_tx: self.pause_tx,
            pause_rx: self.pause_rx,
            tool_output_limits: self.tool_output_limits,
            prune_config: self.prune_config,
            token_estimator: self.token_estimator,
            savings_estimator: self.savings_estimator,
            prune_observer: self.prune_observer,
            cache_anchor: self.cache_anchor,
            cache_key: self.cache_key,
            _state: PhantomData,
        }
    }
}

fn unit_history_annotation(_: &Item) -> Result<(), String> {
    Ok(())
}

impl<C: LlmClient> Engine<C, Mutable, ()> {
    /// Create a new Engine (in Mutable state) using unit history annotations.
    pub fn new(client: C) -> Self {
        Self::new_annotated(client)
    }

    /// Append unit-annotated items to caller-owned history.
    pub fn append_history(
        &mut self,
        history: &mut History<()>,
        items: impl IntoIterator<Item = Item>,
    ) -> Result<(), EngineError> {
        let mut annotate = unit_history_annotation;
        self.append_history_items(history, items, &mut annotate)
    }

    /// Replace unit-annotated history from plain items.
    pub fn set_history(&mut self, history: &mut History<()>, items: Vec<Item>) {
        history.replace_items(items);
    }

    /// Run using unit annotations.
    pub async fn run(
        self,
        history: &mut History<()>,
        user_input: impl Into<String>,
    ) -> EngineRunOutput<C> {
        let mut annotate = unit_history_annotation;
        self.run_with_annotation(history, user_input, &mut annotate)
            .await
    }

    /// Resume using unit annotations.
    pub async fn resume(self, history: &mut History<()>) -> EngineRunOutput<C> {
        let mut annotate = unit_history_annotation;
        self.resume_with_annotation(history, &mut annotate).await
    }
}

impl<C: LlmClient, A: Send + Sync> Engine<C, Locked, A> {
    /// Execute a turn
    ///
    /// Adds a new user message to history and sends a request to the LLM.
    /// Automatically loops if there are tool calls.
    pub async fn run_with_annotation(
        &mut self,
        history: &mut History<A>,
        user_input: impl Into<String>,
        annotate: &mut impl FnMut(&Item) -> Result<A, String>,
    ) -> EngineRunExit {
        let result = self
            .run_result_with_annotation(history, user_input.into(), annotate)
            .await;
        self.finalize_run_exit(history, result).await
    }

    async fn run_result_with_annotation(
        &mut self,
        history: &mut History<A>,
        user_input: String,
        annotate: &mut impl FnMut(&Item) -> Result<A, String>,
    ) -> Result<EngineResult, EngineError> {
        // Supplying new user input abandons any paused/yielded logical run.
        self.active_run_turn_count = None;
        self.active_run_id = None;
        self.start_logical_run();
        let mut user_item = Item::user_message(user_input);
        let invocation = self.interceptor_invocation(InterceptorPhase::PromptSubmit, None, None, 0);
        let prompt_action = self
            .interceptor
            .on_prompt_submit(PromptSubmitContext {
                invocation,
                item: &mut user_item,
                history: history.entries(),
            })
            .await
            .map_err(|error| {
                EngineError::from(InterceptorFailure::new(
                    InterceptorPhase::PromptSubmit,
                    error,
                ))
            })?;
        let extras = match prompt_action {
            PromptAction::Cancel(reason) => return Err(EngineError::Aborted(reason)),
            PromptAction::Continue => Vec::new(),
            PromptAction::ContinueWith(items) => items,
        };
        self.append_history_items(history, std::iter::once(user_item), annotate)?;
        if !extras.is_empty() {
            self.append_history_items(history, extras, annotate)?;
        }
        match self.run_turn_loop(history, annotate).await {
            Err(EngineError::PauseRequested) => Ok(EngineResult::Paused),
            other => other,
        }
    }

    /// Resume execution (from Paused state).
    pub async fn resume_with_annotation(
        &mut self,
        history: &mut History<A>,
        annotate: &mut impl FnMut(&Item) -> Result<A, String>,
    ) -> EngineRunExit {
        let result = self.resume_result_with_annotation(history, annotate).await;
        self.finalize_run_exit(history, result).await
    }

    async fn resume_result_with_annotation(
        &mut self,
        history: &mut History<A>,
        annotate: &mut impl FnMut(&Item) -> Result<A, String>,
    ) -> Result<EngineResult, EngineError> {
        self.ensure_logical_run();
        match self.run_turn_loop(history, annotate).await {
            Err(EngineError::PauseRequested) => Ok(EngineResult::Paused),
            other => other,
        }
    }

    /// Get the prefix length at lock time
    pub fn locked_prefix_len(&self) -> usize {
        self.locked_prefix_len
    }

    /// Unlock and return to Mutable state
    ///
    /// Note: After this operation, subsequent requests may not hit the cache.
    /// Use only when you need to edit history.
    pub fn unlock(self) -> Engine<C, Mutable, A> {
        Engine {
            client: self.client,
            retry_policy: self.retry_policy,
            timeline: self.timeline,
            text_block_collector: self.text_block_collector,
            tool_call_collector: self.tool_call_collector,
            thinking_block_collector: self.thinking_block_collector,
            tool_server: self.tool_server,
            interceptor: self.interceptor,
            system_prompt: self.system_prompt,
            locked_prefix_len: 0,
            turn_count: self.turn_count,
            active_run_turn_count: self.active_run_turn_count,
            active_run_id: self.active_run_id,
            next_run_id: self.next_run_id,
            interceptor_invocation_count: self.interceptor_invocation_count,
            last_run_exit_observer_failure: self.last_run_exit_observer_failure,
            llm_call_count: self.llm_call_count,
            tool_execution_batch_count: self.tool_execution_batch_count,
            max_turns: self.max_turns,
            tool_call_dispatch_mode: self.tool_call_dispatch_mode,
            early_dispatch_deferred_warned_for: self.early_dispatch_deferred_warned_for,
            tool_execution_policy: self.tool_execution_policy,
            turn_start_cbs: self.turn_start_cbs,
            turn_end_cbs: self.turn_end_cbs,
            llm_call_start_cbs: self.llm_call_start_cbs,
            llm_call_end_cbs: self.llm_call_end_cbs,
            llm_retry_cbs: self.llm_retry_cbs,
            llm_continuation_cbs: self.llm_continuation_cbs,
            stream_event_cbs: self.stream_event_cbs,
            lifecycle_trace_cbs: self.lifecycle_trace_cbs,
            warning_cbs: self.warning_cbs,
            tool_result_cbs: self.tool_result_cbs,
            history_append_cbs: self.history_append_cbs,
            image_rejection_handler: self.image_rejection_handler,
            request_config: self.request_config,

            cancel_tx: self.cancel_tx,
            cancel_rx: self.cancel_rx,
            pause_tx: self.pause_tx,
            pause_rx: self.pause_rx,
            tool_output_limits: self.tool_output_limits,
            prune_config: self.prune_config,
            token_estimator: self.token_estimator,
            savings_estimator: self.savings_estimator,
            prune_observer: self.prune_observer,
            cache_anchor: self.cache_anchor,
            cache_key: self.cache_key,
            _state: PhantomData,
        }
    }
}

impl<C: LlmClient> Engine<C, Locked, ()> {
    /// Run another turn using unit annotations.
    pub async fn run(
        &mut self,
        history: &mut History<()>,
        user_input: impl Into<String>,
    ) -> EngineRunExit {
        let mut annotate = unit_history_annotation;
        self.run_with_annotation(history, user_input, &mut annotate)
            .await
    }

    /// Resume using unit annotations.
    pub async fn resume(&mut self, history: &mut History<()>) -> EngineRunExit {
        let mut annotate = unit_history_annotation;
        self.resume_with_annotation(history, &mut annotate).await
    }
}

enum FirstStreamEvent {
    Ready(ResponseStream),
    Empty(ResponseStream),
}

async fn wait_for_first_stream_event(
    mut stream: ResponseStream,
    timeout: std::time::Duration,
) -> Result<FirstStreamEvent, ClientError> {
    match tokio::time::timeout(timeout, stream.next()).await {
        Ok(Some(first)) => {
            let first = first?;
            let stream = futures::stream::once(async move { Ok(first) }).chain(stream);
            Ok(FirstStreamEvent::Ready(Box::pin(stream)))
        }
        Ok(None) => Ok(FirstStreamEvent::Empty(stream)),
        Err(_) => Err(ClientError::Timeout {
            phase: "stream_first_event",
            timeout,
        }),
    }
}

fn items_trace_payload(
    items: &[Item],
    tools_len: usize,
    cache_anchor: Option<usize>,
    cache_key_present: bool,
) -> Value {
    let last = items.last();
    let last_tool_result = match last {
        Some(Item::ToolResult {
            call_id,
            summary,
            content,
            is_error,
            ..
        }) => {
            let tool_name = items.iter().rev().find_map(|item| match item {
                Item::ToolCall {
                    call_id: candidate,
                    name,
                    ..
                } if candidate == call_id => Some(name.as_str()),
                _ => None,
            });
            Some(json!({
                "call_id": call_id,
                "tool_name": tool_name,
                "summary": summary,
                "summary_bytes": summary.len(),
                "content_bytes": content.as_ref().map(|s| s.len()).unwrap_or(0),
                "is_error": is_error,
            }))
        }
        _ => None,
    };

    let mut reasoning_items = 0usize;
    let mut reasoning_encrypted_content_count = 0usize;
    let mut reasoning_encrypted_content_bytes = 0usize;
    for item in items {
        if let Item::Reasoning {
            encrypted_content, ..
        } = item
        {
            reasoning_items += 1;
            if let Some(encrypted) = encrypted_content {
                reasoning_encrypted_content_count += 1;
                reasoning_encrypted_content_bytes += encrypted.len();
            }
        }
    }

    json!({
        "items_len": items.len(),
        "items_json_bytes": serde_json::to_vec(items).map(|bytes| bytes.len()).ok(),
        "tools_len": tools_len,
        "cache_anchor": cache_anchor,
        "cache_key_present": cache_key_present,
        "reasoning_items": reasoning_items,
        "reasoning_encrypted_content_count": reasoning_encrypted_content_count,
        "reasoning_encrypted_content_bytes": reasoning_encrypted_content_bytes,
        "last_item_kind": last.map(item_kind),
        "last_item_json_bytes": last.and_then(|item| serde_json::to_vec(item).ok().map(|bytes| bytes.len())),
        "last_tool_result": last_tool_result,
    })
}

fn item_kind(item: &Item) -> &'static str {
    match item {
        Item::Message { .. } => "message",
        Item::AssistantResponseBoundary { .. } => "assistant_response_boundary",
        Item::ToolCall { .. } => "tool_call",
        Item::ToolResult { .. } => "tool_result",
        Item::Reasoning { .. } => "reasoning",
    }
}

/// Pair each result with one preceding unanswered occurrence, never with a later
/// call that happens to reuse the provider ID. Keep the exact annotated entries
/// so dispatch and restoration resolve the same host-owned identity.
fn unanswered_tool_call_entries<A>(history: &History<A>) -> Vec<&HistoryEntry<A>> {
    let mut calls = Vec::new();
    let mut by_provider_id: HashMap<&str, VecDeque<usize>> = HashMap::new();
    for entry in history.entries() {
        match &entry.item {
            Item::ToolCall { call_id, .. } => {
                by_provider_id
                    .entry(call_id.as_str())
                    .or_default()
                    .push_back(calls.len());
                calls.push(Some(entry));
            }
            Item::ToolResult { call_id, .. } => {
                if let Some(queue) = by_provider_id.get_mut(call_id.as_str())
                    && let Some(index) = queue.pop_front()
                {
                    calls[index] = None;
                }
            }
            _ => {}
        }
    }
    calls.into_iter().flatten().collect()
}

#[cfg(test)]
#[path = "tests/unavailable_tool.rs"]
mod unavailable_tool_tests;

#[cfg(test)]
#[path = "tests/tool_call_identity.rs"]
mod tool_call_identity_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::{Attachment, ImageAttachment};
    use std::time::Duration;

    #[test]
    fn client_change_invalidates_model_estimates_but_preserves_conversation_key() {
        use crate::llm_client::scheme::{Scheme, openai_chat::OpenAIScheme};
        use crate::llm_client::transport::{HttpTransport, ResolvedAuth};
        let make_client = |model| {
            let scheme = OpenAIScheme::new();
            HttpTransport::new(
                scheme.clone(),
                model,
                "http://unused.invalid",
                ResolvedAuth::None,
                scheme.default_capability(),
            )
            .with_context_window(20_000)
        };
        let mut engine = Engine::new(make_client("old"));
        engine.set_token_estimator(Some(Box::new(|_| Vec::new())));
        engine.set_savings_estimator(Some(Box::new(|_, _| 0)));
        engine.set_cache_anchor(Some(0));
        engine.set_cache_key(Some("same-conversation".into()));
        let next = make_client("new");
        engine
            .validate_client_change(&next, &History::new())
            .unwrap();
        engine.replace_client(next);
        assert!(engine.token_estimator.is_none());
        assert!(engine.savings_estimator.is_none());
        let request = engine.build_request(&[], &[Item::user_message("preserved")]);
        assert_eq!(request.cache_anchor, None);
        assert_eq!(request.cache_key.as_deref(), Some("same-conversation"));
        assert_eq!(request.items, vec![Item::user_message("preserved")]);
    }

    #[test]
    fn tool_execution_attempt_fence_rejects_duplicate_and_stale_results() {
        let mut fence = ToolExecutionAttemptFence::default();
        fence.register("call".to_string(), "attempt-1".to_string());
        assert!(fence.can_commit("call", "attempt-1"));
        assert!(fence.commit_terminal("call", "attempt-1"));
        assert!(!fence.commit_terminal("call", "attempt-1"));

        fence.register("call".to_string(), "attempt-2".to_string());
        assert_eq!(fence.attempt_id("call"), Some("attempt-2"));
        assert!(!fence.can_commit("call", "attempt-1"));
        assert!(!fence.commit_terminal("call", "attempt-1"));
        assert!(fence.commit_terminal("call", "attempt-2"));
    }

    #[test]
    fn provider_projection_reorders_results_and_remaps_cache_anchor() {
        let items = vec![
            Item::tool_call_json("call_slow", "slow", serde_json::json!({})),
            Item::tool_call_json("call_fast", "fast", serde_json::json!({})),
            Item::tool_result_item("call_fast", "fast result", None, false),
            Item::tool_result_item("call_slow", "slow result", None, false),
        ];

        let projection = materialize_provider_history(&items);
        let result_order: Vec<_> = projection
            .items
            .iter()
            .filter_map(|item| match item {
                Item::ToolResult { call_id, .. } => Some(call_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(result_order, ["call_slow", "call_fast"]);
        assert_eq!(projection.original_to_projected_index, [0, 1, 3, 2]);
    }

    #[test]
    fn provider_projection_groups_interleaved_calls_and_results_in_model_order() {
        let items = vec![
            Item::tool_call_json("call_second", "second", serde_json::json!({}))
                .with_tool_execution_metadata(1, Some("batch:call_second".to_string()))
                .with_status(ItemStatus::InProgress),
            Item::tool_result("call_second", "second result"),
            Item::tool_call_json("call_first", "first", serde_json::json!({}))
                .with_tool_execution_metadata(0, Some("batch:call_first".to_string()))
                .with_status(ItemStatus::InProgress),
            Item::tool_result("call_first", "first result"),
        ];

        let projection = materialize_provider_history(&items);
        let order = projection
            .items
            .iter()
            .map(|item| match item {
                Item::ToolCall { call_id, .. } => format!("call:{call_id}"),
                Item::ToolResult { call_id, .. } => format!("result:{call_id}"),
                _ => unreachable!(),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            order,
            [
                "call:call_first",
                "call:call_second",
                "result:call_first",
                "result:call_second",
            ]
        );
        assert_eq!(projection.original_to_projected_index, [1, 3, 0, 2]);
    }

    #[test]
    fn provider_projection_keeps_complete_response_before_early_results() {
        let items = vec![
            Item::assistant_response_boundary("response-1"),
            Item::tool_call_json("call_second", "second", serde_json::json!({}))
                .with_tool_execution_metadata(1, Some("batch:call_second".to_string()))
                .with_status(ItemStatus::InProgress),
            Item::tool_result("call_second", "second result"),
            Item::assistant_message("trailing text"),
            Item::reasoning("trailing reasoning"),
            Item::tool_call_json("call_first", "first", serde_json::json!({}))
                .with_tool_execution_metadata(0, Some("batch:call_first".to_string()))
                .with_status(ItemStatus::InProgress),
            Item::tool_result("call_first", "first result"),
        ];

        let projection = materialize_provider_history(&items);
        let order = projection
            .items
            .iter()
            .map(|item| match item {
                Item::Message { .. } => "text".to_string(),
                Item::Reasoning { .. } => "reasoning".to_string(),
                Item::ToolCall { call_id, .. } => format!("call:{call_id}"),
                Item::ToolResult { call_id, .. } => format!("result:{call_id}"),
                Item::AssistantResponseBoundary { .. } => panic!("boundary leaked"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            order,
            [
                "call:call_first",
                "text",
                "reasoning",
                "call:call_second",
                "result:call_first",
                "result:call_second",
            ]
        );
        assert_eq!(
            projection.original_to_projected_index,
            [0, 0, 5, 1, 2, 3, 4]
        );
    }

    #[test]
    fn tool_attachment_round_trips_through_durable_history_json() {
        let body: Arc<[u8]> = Arc::from(&b"image-body"[..]);
        let items = vec![Item::tool_result_item_with_attachments(
            "call_image",
            "attached",
            None,
            false,
            vec![Attachment::Image(ImageAttachment::new(
                "image/png",
                body.clone(),
            ))],
        )];

        let persisted = serde_json::to_string(&items).unwrap();
        assert!(persisted.contains("aW1hZ2UtYm9keQ=="));
        let restored: Vec<Item> = serde_json::from_str(&persisted).unwrap();
        assert_eq!(restored, items);
        assert!(matches!(
            &restored[0],
            Item::ToolResult { attachments, .. }
                if matches!(
                    attachments.as_slice(),
                    [Attachment::Image(image)]
                        if image.mime_type() == "image/png" && image.data() == body.as_ref()
                )
        ));
    }

    #[tokio::test]
    async fn first_stream_event_timeout_returns_retryable_timeout() {
        let stream: ResponseStream = Box::pin(futures::stream::pending());
        let err = match wait_for_first_stream_event(stream, Duration::from_millis(5)).await {
            Ok(_) => panic!("expected first event timeout"),
            Err(err) => err,
        };

        assert!(is_retryable(&err));
        assert!(matches!(
            err,
            ClientError::Timeout {
                phase: "stream_first_event",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn first_stream_event_is_replayed_after_probe() {
        let first = Event::Status(crate::llm_client::event::StatusEvent {
            status: crate::llm_client::event::ResponseStatus::Started,
        });
        let stream: ResponseStream = Box::pin(futures::stream::once({
            let first = first.clone();
            async move { Ok(first) }
        }));

        let FirstStreamEvent::Ready(mut stream) =
            wait_for_first_stream_event(stream, Duration::from_secs(1))
                .await
                .unwrap()
        else {
            panic!("expected first event to be buffered");
        };

        let replayed = stream.next().await.unwrap().unwrap();
        assert_eq!(replayed, first);
    }
}
