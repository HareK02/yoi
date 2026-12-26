//! Parallel tool execution tests
//!
//! Verify that Engine executes multiple tools in parallel.
//!
//! The `execution_failures` suite connects registered tools, both dispatch modes,
//! history commit, and the next model request using the shared deterministic LLM
//! client. Its failure output is a provider fixture: public domain projection and
//! real SessionStore persistence belong to worker's `failure_results` integration
//! target. Run with `cargo test -p agen --test parallel_execution_test execution_failures`;
//! no live service or timing-based synchronization is required by that suite.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agen::interceptor::{
    AssistantTurnEndContext, Interceptor, InterceptorError, InterceptorErrorCategory,
    InterceptorPhase, InterceptorResult, PostToolAction, PreToolAction, ToolCallInfo,
    ToolResultInfo, TurnEndAction,
};
use agen::llm_client::event::{Event, ResponseStatus, StatusEvent};
use agen::llm_client::{
    ClientError, LlmClient, Request, ResponseStream, ToolCallCompletionSupport,
};
use agen::tool::{
    Tool, ToolDefinition, ToolError, ToolExecutionContext, ToolMeta, ToolOutput, ToolResult,
    ToolResultDisposition,
};
use agen::{
    Engine, EngineConfig, EngineError, EngineRunExit, History, Item, RunInterruptionReason,
    ToolCallDispatchMode, ToolExecutionPolicy,
};
use async_trait::async_trait;

mod common;
use common::MockLlmClient;

// =============================================================================
// Parallel Execution Test Tools
// =============================================================================

/// Tool that waits for a specified time before responding
#[derive(Clone)]
struct SlowTool {
    name: String,
    delay_ms: u64,
    call_count: Arc<AtomicUsize>,
}

impl SlowTool {
    fn new(name: impl Into<String>, delay_ms: u64) -> Self {
        Self {
            name: name.into(),
            delay_ms,
            call_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn call_count(&self) -> usize {
        self.call_count.load(Ordering::SeqCst)
    }

    /// Create ToolDefinition
    fn definition(&self) -> ToolDefinition {
        let tool = self.clone();
        Arc::new(move || {
            let meta = ToolMeta::new(&tool.name)
                .description("A tool that waits before responding")
                .input_schema(serde_json::json!({
                    "type": "object",
                    "properties": {}
                }));
            (meta, Arc::new(tool.clone()) as Arc<dyn Tool>)
        })
    }
}

#[async_trait]
impl Tool for SlowTool {
    async fn execute(
        &self,
        _input_json: &str,
        _ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
        Ok(format!("Completed after {}ms", self.delay_ms).into())
    }
}

#[derive(Clone)]
struct FirstAttemptHangsTool {
    calls: Arc<AtomicUsize>,
}

impl FirstAttemptHangsTool {
    fn new() -> Self {
        Self {
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn definition(&self) -> ToolDefinition {
        let tool = self.clone();
        Arc::new(move || {
            let meta = ToolMeta::new("hang_once")
                .description("Hangs on the first execution attempt")
                .input_schema(serde_json::json!({"type": "object"}));
            (meta, Arc::new(tool.clone()) as Arc<dyn Tool>)
        })
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Tool for FirstAttemptHangsTool {
    async fn execute(
        &self,
        _input_json: &str,
        _ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
        if attempt == 0 {
            std::future::pending::<()>().await;
        }
        Ok("completed on retry".to_string().into())
    }
}

#[derive(Clone)]
struct CooperativeCancelTool {
    calls: Arc<AtomicUsize>,
    cancelled: Arc<tokio::sync::Notify>,
}

impl CooperativeCancelTool {
    fn new() -> Self {
        Self {
            calls: Arc::new(AtomicUsize::new(0)),
            cancelled: Arc::new(tokio::sync::Notify::new()),
        }
    }

    fn definition(&self) -> ToolDefinition {
        let tool = self.clone();
        Arc::new(move || {
            let meta = ToolMeta::new("cooperative")
                .description("Returns bounded progress after cancellation")
                .input_schema(serde_json::json!({"type": "object"}));
            (meta, Arc::new(tool.clone()) as Arc<dyn Tool>)
        })
    }
}

#[async_trait]
impl Tool for CooperativeCancelTool {
    async fn execute(
        &self,
        _input_json: &str,
        _ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.cancelled.notified().await;
        Err(ToolError::Cancelled(ToolOutput {
            summary: "cooperative command cancelled".to_string(),
            content: Some("stdout before cancellation\nstderr before cancellation".to_string()),
            attachments: Vec::new(),
        }))
    }

    async fn cancel(&self, _call_id: &str) -> Result<(), ToolError> {
        self.cancelled.notify_one();
        Ok(())
    }
}

#[derive(Clone)]
struct SafePauseTool {
    calls: Arc<AtomicUsize>,
    cancellations: Arc<AtomicUsize>,
    release: Arc<tokio::sync::Notify>,
}

impl SafePauseTool {
    fn new() -> Self {
        Self {
            calls: Arc::new(AtomicUsize::new(0)),
            cancellations: Arc::new(AtomicUsize::new(0)),
            release: Arc::new(tokio::sync::Notify::new()),
        }
    }

    fn definition(&self) -> ToolDefinition {
        let tool = self.clone();
        Arc::new(move || {
            let meta = ToolMeta::new("safe_pause")
                .description("Waits for a safe-boundary release")
                .input_schema(serde_json::json!({"type": "object"}));
            (meta, Arc::new(tool.clone()) as Arc<dyn Tool>)
        })
    }
}

#[async_trait]
impl Tool for SafePauseTool {
    async fn execute(
        &self,
        _input_json: &str,
        _ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.release.notified().await;
        Ok(ToolOutput {
            summary: "safe-boundary complete".to_string(),
            content: Some("safe-boundary complete".to_string()),
            attachments: Vec::new(),
        })
    }

    async fn cancel(&self, _call_id: &str) -> Result<(), ToolError> {
        self.cancellations.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[derive(Clone)]
struct ContextRecordingTool {
    name: String,
    contexts: Arc<Mutex<Vec<ToolExecutionContext>>>,
}

impl ContextRecordingTool {
    fn new(name: impl Into<String>, contexts: Arc<Mutex<Vec<ToolExecutionContext>>>) -> Self {
        Self {
            name: name.into(),
            contexts,
        }
    }

    fn definition(&self) -> ToolDefinition {
        let tool = self.clone();
        Arc::new(move || {
            let meta = ToolMeta::new(&tool.name)
                .description("Records tool execution context")
                .input_schema(serde_json::json!({"type": "object"}));
            (meta, Arc::new(tool.clone()) as Arc<dyn Tool>)
        })
    }
}

#[async_trait]
impl Tool for ContextRecordingTool {
    async fn execute(
        &self,
        _input_json: &str,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        self.contexts.lock().unwrap().push(ctx);
        Ok("recorded".to_string().into())
    }
}

#[derive(Clone)]
struct ControlledStreamClient {
    receiver: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<Result<Event, ClientError>>>>>,
    completion_support: ToolCallCompletionSupport,
    stream_calls: Arc<AtomicUsize>,
}

impl ControlledStreamClient {
    fn new(
        completion_support: ToolCallCompletionSupport,
    ) -> (
        Self,
        tokio::sync::mpsc::UnboundedSender<Result<Event, ClientError>>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (
            Self {
                receiver: Arc::new(Mutex::new(Some(rx))),
                completion_support,
                stream_calls: Arc::new(AtomicUsize::new(0)),
            },
            tx,
        )
    }

    fn stream_count(&self) -> usize {
        self.stream_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl LlmClient for ControlledStreamClient {
    async fn stream(&self, _request: Request) -> Result<ResponseStream, ClientError> {
        self.stream_calls.fetch_add(1, Ordering::SeqCst);
        let mut rx = self
            .receiver
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| ClientError::Api {
                status: Some(500),
                code: Some("controlled_stream_exhausted".to_string()),
                message: "controlled stream already consumed".to_string(),
                retry_after: None,
            })?;
        Ok(Box::pin(futures::stream::poll_fn(move |cx| {
            rx.poll_recv(cx)
        })))
    }

    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }

    fn tool_call_completion_support(&self) -> ToolCallCompletionSupport {
        self.completion_support
    }
}

#[derive(Clone)]
struct MultiControlledStreamClient {
    receivers: Arc<
        Mutex<
            std::collections::VecDeque<
                tokio::sync::mpsc::UnboundedReceiver<Result<Event, ClientError>>,
            >,
        >,
    >,
}

impl MultiControlledStreamClient {
    fn new(
        response_count: usize,
    ) -> (
        Self,
        Vec<tokio::sync::mpsc::UnboundedSender<Result<Event, ClientError>>>,
    ) {
        let mut senders = Vec::with_capacity(response_count);
        let mut receivers = std::collections::VecDeque::with_capacity(response_count);
        for _ in 0..response_count {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            senders.push(tx);
            receivers.push_back(rx);
        }
        (
            Self {
                receivers: Arc::new(Mutex::new(receivers)),
            },
            senders,
        )
    }
}

#[async_trait]
impl LlmClient for MultiControlledStreamClient {
    async fn stream(&self, _request: Request) -> Result<ResponseStream, ClientError> {
        let mut rx =
            self.receivers
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| ClientError::Api {
                    status: Some(500),
                    code: Some("multi_controlled_stream_exhausted".to_string()),
                    message: "controlled responses exhausted".to_string(),
                    retry_after: None,
                })?;
        Ok(Box::pin(futures::stream::poll_fn(move |cx| {
            rx.poll_recv(cx)
        })))
    }

    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }

    fn tool_call_completion_support(&self) -> ToolCallCompletionSupport {
        ToolCallCompletionSupport::PerBlock
    }
}

#[derive(Clone)]
struct BoundedStreamClient {
    receiver: Arc<Mutex<Option<tokio::sync::mpsc::Receiver<Result<Event, ClientError>>>>>,
}

impl BoundedStreamClient {
    fn new(capacity: usize) -> (Self, tokio::sync::mpsc::Sender<Result<Event, ClientError>>) {
        let (tx, rx) = tokio::sync::mpsc::channel(capacity);
        (
            Self {
                receiver: Arc::new(Mutex::new(Some(rx))),
            },
            tx,
        )
    }
}

#[async_trait]
impl LlmClient for BoundedStreamClient {
    async fn stream(&self, _request: Request) -> Result<ResponseStream, ClientError> {
        let mut rx = self
            .receiver
            .lock()
            .unwrap()
            .take()
            .expect("bounded stream is consumed once");
        Ok(Box::pin(futures::stream::poll_fn(move |cx| {
            rx.poll_recv(cx)
        })))
    }

    fn clone_boxed(&self) -> Box<dyn LlmClient> {
        Box::new(self.clone())
    }

    fn tool_call_completion_support(&self) -> ToolCallCompletionSupport {
        ToolCallCompletionSupport::PerBlock
    }
}

#[derive(Clone)]
struct BarrierTool {
    name: &'static str,
    starts: Arc<AtomicUsize>,
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl BarrierTool {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            starts: Arc::new(AtomicUsize::new(0)),
            started: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        }
    }

    fn definition(&self) -> ToolDefinition {
        let tool = self.clone();
        Arc::new(move || {
            (
                ToolMeta::new(tool.name).input_schema(serde_json::json!({"type":"object"})),
                Arc::new(tool.clone()) as Arc<dyn Tool>,
            )
        })
    }
}

#[async_trait]
impl Tool for BarrierTool {
    async fn execute(
        &self,
        _input_json: &str,
        _ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        self.release.notified().await;
        Ok(format!("{} complete", self.name).into())
    }
}

// =============================================================================
// Tests
// =============================================================================

#[tokio::test]
async fn explicit_after_response_dispatch_waits_for_response_completion() {
    let (client, tx) = ControlledStreamClient::new(ToolCallCompletionSupport::PerBlock);
    let tool = BarrierTool::new("barrier_default");
    let probe = tool.clone();
    let mut engine = Engine::new(client);
    engine.set_max_turns(Some(1));
    engine.set_tool_call_dispatch_mode(ToolCallDispatchMode::AfterResponse);
    engine.register_tool(tool.definition());

    let (observed_tx, mut observed_rx) = tokio::sync::mpsc::unbounded_channel();
    engine.on_stream_event(move |_, _, event| {
        if matches!(event, Event::Ping(_)) {
            let _ = observed_tx.send(());
        }
    });
    let run = tokio::spawn(async move {
        let mut history = History::new();
        let output = engine.run(&mut history, "run").await;
        (output, history)
    });

    tx.send(Ok(Event::tool_use_start(
        0,
        "call_default",
        "barrier_default",
    )))
    .unwrap();
    tx.send(Ok(Event::tool_input_delta(0, r#"{}"#))).unwrap();
    tx.send(Ok(Event::tool_use_stop(0))).unwrap();
    tx.send(Ok(Event::ping())).unwrap();
    observed_rx.recv().await.unwrap();
    assert_eq!(probe.starts.load(Ordering::SeqCst), 0);

    tx.send(Ok(Event::Status(StatusEvent {
        status: ResponseStatus::Completed,
    })))
    .unwrap();
    drop(tx);
    tokio::time::timeout(Duration::from_secs(1), probe.started.notified())
        .await
        .expect("tool starts after response completion");
    probe.release.notify_one();
    let _ = run.await.unwrap();
    assert_eq!(probe.starts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn turn_end_policy_incompatibility_visibly_falls_back_before_side_effects() {
    struct TurnEndPause;

    #[async_trait]
    impl Interceptor for TurnEndPause {
        async fn on_assistant_turn_end(
            &self,
            _context: AssistantTurnEndContext<'_>,
        ) -> InterceptorResult<TurnEndAction> {
            Ok(TurnEndAction::Pause)
        }
    }

    let (client, tx) = ControlledStreamClient::new(ToolCallCompletionSupport::PerBlock);
    let tool = BarrierTool::new("turn_end_fallback");
    let probe = tool.clone();
    let mut engine = Engine::new(client);
    engine.set_interceptor(TurnEndPause);
    engine.register_tool(tool.definition());
    let (warning_tx, mut warning_rx) = tokio::sync::mpsc::unbounded_channel();
    engine.on_warning(move |warning| {
        let _ = warning_tx.send(warning.to_string());
    });
    let (ping_tx, mut ping_rx) = tokio::sync::mpsc::unbounded_channel();
    engine.on_stream_event(move |_, _, event| {
        if matches!(event, Event::Ping(_)) {
            let _ = ping_tx.send(());
        }
    });

    let run = tokio::spawn(async move {
        let mut history = History::new();
        let output = engine.run(&mut history, "run").await;
        (output, history)
    });
    tx.send(Ok(Event::tool_use_start(
        0,
        "call_turn_end_fallback",
        "turn_end_fallback",
    )))
    .unwrap();
    tx.send(Ok(Event::tool_input_delta(0, r#"{}"#))).unwrap();
    tx.send(Ok(Event::tool_use_stop(0))).unwrap();
    tx.send(Ok(Event::ping())).unwrap();
    ping_rx.recv().await.unwrap();
    assert_eq!(probe.starts.load(Ordering::SeqCst), 0);
    assert!(
        warning_rx
            .recv()
            .await
            .is_some_and(|warning| warning.contains("whole-response turn-end gate"))
    );

    tx.send(Ok(Event::Status(StatusEvent {
        status: ResponseStatus::Completed,
    })))
    .unwrap();
    drop(tx);
    let (output, _history) = run.await.unwrap();
    assert!(matches!(output.result, EngineRunExit::Paused));
    assert_eq!(probe.starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn blocking_pre_tool_policy_keeps_receiving_stream_and_services_pause() {
    struct BlockingEarlyPolicy {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl Interceptor for BlockingEarlyPolicy {
        fn supports_early_tool_dispatch(&self) -> bool {
            true
        }

        async fn pre_tool_call(
            &self,
            _info: &mut ToolCallInfo<'_>,
        ) -> InterceptorResult<PreToolAction> {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(PreToolAction::Continue)
        }
    }

    let (client, tx) = BoundedStreamClient::new(1);
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let tool = SlowTool::new("blocked_policy_tool", 0);
    let probe = tool.clone();
    let mut engine = Engine::new(client);
    engine.set_tool_call_dispatch_mode(ToolCallDispatchMode::OnToolCallComplete);
    engine.set_interceptor(BlockingEarlyPolicy {
        entered: entered.clone(),
        release,
    });
    engine.register_tool(tool.definition());
    let pause = engine.pause_sender();
    let run = tokio::spawn(async move {
        let mut history = History::new();
        let output = engine.run(&mut history, "run").await;
        (output, history)
    });

    tx.send(Ok(Event::tool_use_start(
        0,
        "call_blocked_policy",
        "blocked_policy_tool",
    )))
    .await
    .unwrap();
    tx.send(Ok(Event::tool_input_delta(0, r#"{}"#)))
        .await
        .unwrap();
    tx.send(Ok(Event::tool_use_stop(0))).await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), entered.notified())
        .await
        .expect("pre-tool policy entered");

    tx.send(Ok(Event::ping())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), tx.send(Ok(Event::ping())))
        .await
        .expect("background pump continues draining the bounded provider stream")
        .unwrap();
    pause.send(()).await.unwrap();
    drop(tx);

    let (output, mut history) = run.await.unwrap();
    assert!(matches!(output.result, EngineRunExit::Paused));
    assert_eq!(probe.call_count(), 0);
    assert!(history.items().any(|item| matches!(
        item,
        Item::ToolCall {
            call_id,
            execution_id: None,
            status: Some(agen::llm_client::ItemStatus::Completed),
            ..
        } if call_id == "call_blocked_policy"
    )));

    let mut restored = Engine::new(MockLlmClient::new(vec![Event::Status(StatusEvent {
        status: ResponseStatus::Completed,
    })]));
    restored.register_tool(probe.definition());
    let _ = restored.resume(&mut history).await;
    assert_eq!(probe.call_count(), 1);
    assert!(history.items().any(|item| matches!(
        item,
        Item::ToolResult { call_id, .. } if call_id == "call_blocked_policy"
    )));
}

#[tokio::test]
async fn blocking_pre_tool_policy_keeps_receiving_stream_and_services_cancel() {
    struct BlockingEarlyPolicy {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl Interceptor for BlockingEarlyPolicy {
        fn supports_early_tool_dispatch(&self) -> bool {
            true
        }

        async fn pre_tool_call(
            &self,
            _info: &mut ToolCallInfo<'_>,
        ) -> InterceptorResult<PreToolAction> {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(PreToolAction::Continue)
        }
    }

    let (client, tx) = BoundedStreamClient::new(1);
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let tool = SlowTool::new("cancelled_policy_tool", 0);
    let probe = tool.clone();
    let mut engine = Engine::new(client);
    engine.set_tool_call_dispatch_mode(ToolCallDispatchMode::OnToolCallComplete);
    engine.set_interceptor(BlockingEarlyPolicy {
        entered: entered.clone(),
        release,
    });
    engine.register_tool(tool.definition());
    let cancel = engine.cancel_sender();
    let run = tokio::spawn(async move {
        let mut history = History::new();
        let output = engine.run(&mut history, "run").await;
        (output, history)
    });

    tx.send(Ok(Event::tool_use_start(
        0,
        "call_cancelled_policy",
        "cancelled_policy_tool",
    )))
    .await
    .unwrap();
    tx.send(Ok(Event::tool_input_delta(0, r#"{}"#)))
        .await
        .unwrap();
    tx.send(Ok(Event::tool_use_stop(0))).await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), entered.notified())
        .await
        .expect("pre-tool policy entered");

    tx.send(Ok(Event::ping())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), tx.send(Ok(Event::ping())))
        .await
        .expect("background pump continues draining the bounded provider stream")
        .unwrap();
    cancel.send(()).await.unwrap();
    drop(tx);

    let (output, mut history) = tokio::time::timeout(Duration::from_secs(1), run)
        .await
        .expect("cancel does not deadlock the bounded stream pump")
        .unwrap();
    assert!(matches!(
        output.result,
        EngineRunExit::Interrupted(RunInterruptionReason::Cancelled)
    ));
    assert_eq!(probe.call_count(), 0);
    assert!(history.items().any(|item| matches!(
        item,
        Item::ToolCall {
            call_id,
            execution_id: None,
            status: Some(agen::llm_client::ItemStatus::Completed),
            ..
        } if call_id == "call_cancelled_policy"
    )));

    let mut restored = Engine::new(MockLlmClient::new(vec![Event::Status(StatusEvent {
        status: ResponseStatus::Completed,
    })]));
    restored.register_tool(probe.definition());
    let _ = restored.resume(&mut history).await;
    assert_eq!(probe.call_count(), 1);
    assert!(history.items().any(|item| matches!(
        item,
        Item::ToolResult { call_id, .. } if call_id == "call_cancelled_policy"
    )));
}

#[tokio::test]
async fn default_per_block_dispatch_starts_siblings_without_waiting_for_stream_or_prior_result() {
    assert_eq!(
        EngineConfig::default().tool_call_dispatch,
        ToolCallDispatchMode::OnToolCallComplete
    );
    let (client, tx) = ControlledStreamClient::new(ToolCallCompletionSupport::PerBlock);
    let first = BarrierTool::new("barrier_a");
    let second = BarrierTool::new("barrier_b");
    let first_probe = first.clone();
    let second_probe = second.clone();
    let mut engine = Engine::new(client);
    engine.set_max_turns(Some(1));
    engine.register_tool(first.definition());
    engine.register_tool(second.definition());

    let run = tokio::spawn(async move {
        let mut history = History::new();
        let output = engine.run(&mut history, "run both").await;
        (output, history)
    });

    tx.send(Ok(Event::tool_use_start(0, "call_a", "barrier_a")))
        .unwrap();
    tx.send(Ok(Event::tool_input_delta(0, r#"{}"#))).unwrap();
    tx.send(Ok(Event::tool_use_stop(0))).unwrap();
    tokio::time::timeout(Duration::from_secs(1), first_probe.started.notified())
        .await
        .expect("first tool starts while stream is open");

    tx.send(Ok(Event::tool_use_start(1, "call_b", "barrier_b")))
        .unwrap();
    tx.send(Ok(Event::tool_input_delta(1, r#"{}"#))).unwrap();
    tx.send(Ok(Event::tool_use_stop(1))).unwrap();
    tokio::time::timeout(Duration::from_secs(1), second_probe.started.notified())
        .await
        .expect("second tool starts before first completes");
    assert_eq!(first_probe.starts.load(Ordering::SeqCst), 1);
    assert_eq!(second_probe.starts.load(Ordering::SeqCst), 1);

    tx.send(Ok(Event::Status(StatusEvent {
        status: ResponseStatus::Completed,
    })))
    .unwrap();
    drop(tx);
    first_probe.release.notify_one();
    second_probe.release.notify_one();
    let (_output, history) = run.await.unwrap();

    let calls = history
        .iter()
        .filter(|entry| matches!(entry.item, Item::ToolCall { .. }))
        .count();
    let results = history
        .iter()
        .filter(|entry| matches!(entry.item, Item::ToolResult { .. }))
        .count();
    assert_eq!((calls, results), (2, 2));
}

#[tokio::test]
async fn early_terminal_result_commits_while_response_stream_is_open() {
    let (client, tx) = ControlledStreamClient::new(ToolCallCompletionSupport::PerBlock);
    let tool = BarrierTool::new("commit_while_streaming");
    let probe = tool.clone();
    let mut engine = Engine::new(client);
    engine.set_max_turns(Some(1));
    engine.set_tool_call_dispatch_mode(ToolCallDispatchMode::OnToolCallComplete);
    engine.register_tool(tool.definition());
    let (committed_tx, mut committed_rx) = tokio::sync::mpsc::unbounded_channel();
    engine.on_history_append(move |item| {
        if matches!(item, Item::ToolResult { call_id, .. } if call_id == "call_commit_open") {
            let _ = committed_tx.send(());
        }
        Ok(())
    });

    let run = tokio::spawn(async move {
        let mut history = History::new();
        let output = engine.run(&mut history, "run").await;
        (output, history)
    });
    tx.send(Ok(Event::tool_use_start(
        0,
        "call_commit_open",
        "commit_while_streaming",
    )))
    .unwrap();
    tx.send(Ok(Event::tool_input_delta(0, r#"{}"#))).unwrap();
    tx.send(Ok(Event::tool_use_stop(0))).unwrap();
    tokio::time::timeout(Duration::from_secs(1), probe.started.notified())
        .await
        .expect("tool starts while response remains open");
    probe.release.notify_one();
    tokio::time::timeout(Duration::from_secs(1), committed_rx.recv())
        .await
        .expect("terminal result is durably committed before response release")
        .expect("commit notification channel remains open");

    tx.send(Ok(Event::Status(StatusEvent {
        status: ResponseStatus::Completed,
    })))
    .unwrap();
    drop(tx);
    let _ = run.await.unwrap();
}

#[derive(Clone, Copy)]
enum BlockingPostControl {
    Pause,
    Cancel,
}

async fn assert_blocking_post_hook_services_control(control: BlockingPostControl) {
    struct BlockingPostPolicy {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl Interceptor for BlockingPostPolicy {
        fn supports_early_tool_dispatch(&self) -> bool {
            true
        }

        async fn post_tool_call(
            &self,
            _info: &ToolResultInfo<'_>,
        ) -> InterceptorResult<PostToolAction> {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(PostToolAction::Continue)
        }
    }

    let (client, tx) = BoundedStreamClient::new(1);
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let tool = SlowTool::new("blocking_post_tool", 0);
    let mut engine = Engine::new(client);
    engine.set_tool_call_dispatch_mode(ToolCallDispatchMode::OnToolCallComplete);
    engine.set_interceptor(BlockingPostPolicy {
        entered: entered.clone(),
        release,
    });
    engine.register_tool(tool.definition());
    let pause = engine.pause_sender();
    let cancel = engine.cancel_sender();
    let run = tokio::spawn(async move {
        let mut history = History::new();
        let output = engine.run(&mut history, "run").await;
        (output, history)
    });

    tx.send(Ok(Event::tool_use_start(
        0,
        "call_blocking_post",
        "blocking_post_tool",
    )))
    .await
    .unwrap();
    tx.send(Ok(Event::tool_input_delta(0, r#"{}"#)))
        .await
        .unwrap();
    tx.send(Ok(Event::tool_use_stop(0))).await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), entered.notified())
        .await
        .expect("post-tool policy entered after the terminal result was committed");

    tx.send(Ok(Event::ping())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), tx.send(Ok(Event::ping())))
        .await
        .expect("background pump continues draining while post-tool policy blocks")
        .unwrap();
    match control {
        BlockingPostControl::Pause => pause.send(()).await.unwrap(),
        BlockingPostControl::Cancel => cancel.send(()).await.unwrap(),
    }
    drop(tx);

    let (output, history) = tokio::time::timeout(Duration::from_secs(1), run)
        .await
        .expect("control request interrupts the blocked post-tool policy")
        .unwrap();
    match control {
        BlockingPostControl::Pause => assert!(matches!(output.result, EngineRunExit::Paused)),
        BlockingPostControl::Cancel => assert!(matches!(
            output.result,
            EngineRunExit::Interrupted(RunInterruptionReason::Cancelled)
        )),
    }
    assert!(history.items().any(|item| matches!(
        item,
        Item::ToolResult { call_id, .. } if call_id == "call_blocking_post"
    )));
}

#[tokio::test]
async fn blocking_post_tool_policy_services_pause_after_result_commit() {
    assert_blocking_post_hook_services_control(BlockingPostControl::Pause).await;
}

#[tokio::test]
async fn blocking_post_tool_policy_services_cancel_after_result_commit() {
    assert_blocking_post_hook_services_control(BlockingPostControl::Cancel).await;
}

#[tokio::test]
async fn reverse_stop_order_preserves_model_call_indexes() {
    let (client, tx) = ControlledStreamClient::new(ToolCallCompletionSupport::PerBlock);
    let contexts = Arc::new(Mutex::new(Vec::new()));
    let mut engine = Engine::new(client);
    engine.set_max_turns(Some(1));
    engine.set_tool_call_dispatch_mode(ToolCallDispatchMode::OnToolCallComplete);
    engine.register_tool(ContextRecordingTool::new("ordered_a", contexts.clone()).definition());
    engine.register_tool(ContextRecordingTool::new("ordered_b", contexts.clone()).definition());

    let run = tokio::spawn(async move {
        let mut history = History::new();
        let output = engine.run(&mut history, "run").await;
        (output, history)
    });
    tx.send(Ok(Event::tool_use_start(0, "call_order_a", "ordered_a")))
        .unwrap();
    tx.send(Ok(Event::tool_use_start(1, "call_order_b", "ordered_b")))
        .unwrap();
    tx.send(Ok(Event::tool_input_delta(1, r#"{}"#))).unwrap();
    tx.send(Ok(Event::tool_use_stop(1))).unwrap();
    tx.send(Ok(Event::tool_input_delta(0, r#"{}"#))).unwrap();
    tx.send(Ok(Event::tool_use_stop(0))).unwrap();
    tx.send(Ok(Event::Status(StatusEvent {
        status: ResponseStatus::Completed,
    })))
    .unwrap();
    drop(tx);
    let _ = run.await.unwrap();

    let by_id = contexts
        .lock()
        .unwrap()
        .iter()
        .map(|context| (context.call_id.clone(), context.call_index))
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(by_id.get("call_order_a"), Some(&0));
    assert_eq!(by_id.get("call_order_b"), Some(&1));
}

#[tokio::test]
async fn early_pre_and_post_hooks_share_the_exact_response_turn_identity() {
    struct TurnRecordingPolicy {
        events: tokio::sync::mpsc::UnboundedSender<(InterceptorPhase, String, u64)>,
    }

    #[async_trait]
    impl Interceptor for TurnRecordingPolicy {
        fn supports_early_tool_dispatch(&self) -> bool {
            true
        }

        async fn pre_tool_call(
            &self,
            info: &mut ToolCallInfo<'_>,
        ) -> InterceptorResult<PreToolAction> {
            self.events
                .send((
                    InterceptorPhase::PreToolCall,
                    info.call.id.clone(),
                    info.invocation.turn_id.expect("pre hook turn").0,
                ))
                .unwrap();
            Ok(PreToolAction::Continue)
        }

        async fn post_tool_call(
            &self,
            info: &ToolResultInfo<'_>,
        ) -> InterceptorResult<PostToolAction> {
            self.events
                .send((
                    InterceptorPhase::PostToolCall,
                    info.call.id.clone(),
                    info.invocation.turn_id.expect("post hook turn").0,
                ))
                .unwrap();
            Ok(PostToolAction::Continue)
        }
    }

    let (client, mut responses) = MultiControlledStreamClient::new(3);
    let first = responses.remove(0);
    let second = responses.remove(0);
    let third = responses.remove(0);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut engine = Engine::new(client);
    engine.set_tool_call_dispatch_mode(ToolCallDispatchMode::OnToolCallComplete);
    engine.set_interceptor(TurnRecordingPolicy { events: event_tx });
    engine.register_tool(SlowTool::new("turn_identity", 0).definition());
    let run = tokio::spawn(async move {
        let mut history = History::new();
        let output = engine.run(&mut history, "run").await;
        (output, history)
    });

    first
        .send(Ok(Event::tool_use_start(0, "call_turn_0", "turn_identity")))
        .unwrap();
    first.send(Ok(Event::tool_input_delta(0, r#"{}"#))).unwrap();
    first.send(Ok(Event::tool_use_stop(0))).unwrap();
    let pre_0 = event_rx.recv().await.unwrap();
    let post_0 = event_rx.recv().await.unwrap();
    assert_eq!(
        pre_0,
        (InterceptorPhase::PreToolCall, "call_turn_0".into(), 0)
    );
    assert_eq!(
        post_0,
        (InterceptorPhase::PostToolCall, "call_turn_0".into(), 0)
    );
    first
        .send(Ok(Event::Status(StatusEvent {
            status: ResponseStatus::Completed,
        })))
        .unwrap();
    drop(first);

    second
        .send(Ok(Event::tool_use_start(0, "call_turn_1", "turn_identity")))
        .unwrap();
    second
        .send(Ok(Event::tool_input_delta(0, r#"{}"#)))
        .unwrap();
    second.send(Ok(Event::tool_use_stop(0))).unwrap();
    let pre_1 = event_rx.recv().await.unwrap();
    let post_1 = event_rx.recv().await.unwrap();
    assert_eq!(
        pre_1,
        (InterceptorPhase::PreToolCall, "call_turn_1".into(), 1)
    );
    assert_eq!(
        post_1,
        (InterceptorPhase::PostToolCall, "call_turn_1".into(), 1)
    );
    second
        .send(Ok(Event::Status(StatusEvent {
            status: ResponseStatus::Completed,
        })))
        .unwrap();
    drop(second);

    third.send(Ok(Event::text_delta(0, "done"))).unwrap();
    third
        .send(Ok(Event::Status(StatusEvent {
            status: ResponseStatus::Completed,
        })))
        .unwrap();
    drop(third);
    let (output, _) = run.await.unwrap();
    assert!(matches!(output.result, EngineRunExit::Finished));
}

#[tokio::test]
async fn reverse_stop_order_projects_next_provider_request_in_model_order() {
    let first_response = vec![
        Event::tool_use_start(0, "call_project_a", "project_a"),
        Event::tool_use_start(1, "call_project_b", "project_b"),
        Event::tool_input_delta(1, r#"{}"#),
        Event::tool_use_stop(1),
        Event::tool_input_delta(0, r#"{}"#),
        Event::tool_use_stop(0),
        Event::Status(StatusEvent {
            status: ResponseStatus::Completed,
        }),
    ];
    let second_response = vec![
        Event::text_delta(0, "done"),
        Event::Status(StatusEvent {
            status: ResponseStatus::Completed,
        }),
    ];
    let client = MockLlmClient::with_responses(vec![first_response, second_response])
        .with_completion_support(ToolCallCompletionSupport::PerBlock);
    let probe = client.clone();
    let contexts = Arc::new(Mutex::new(Vec::new()));
    let mut engine = Engine::new(client);
    engine.set_tool_call_dispatch_mode(ToolCallDispatchMode::OnToolCallComplete);
    engine.register_tool(ContextRecordingTool::new("project_a", contexts.clone()).definition());
    engine.register_tool(ContextRecordingTool::new("project_b", contexts).definition());
    let mut history = History::new();

    let _ = engine.run(&mut history, "run").await;

    let requests = probe.requests();
    assert_eq!(requests.len(), 2);
    let tool_order = requests[1]
        .items
        .iter()
        .filter_map(|item| match item {
            Item::ToolCall { call_id, .. } => Some(format!("call:{call_id}")),
            Item::ToolResult { call_id, .. } => Some(format!("result:{call_id}")),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        tool_order,
        [
            "call:call_project_a",
            "call:call_project_b",
            "result:call_project_a",
            "result:call_project_b",
        ]
    );
}

#[tokio::test]
async fn later_history_failure_terminalizes_already_started_early_sibling() {
    let (client, tx) = ControlledStreamClient::new(ToolCallCompletionSupport::PerBlock);
    let first = BarrierTool::new("history_first");
    let second = BarrierTool::new("history_second");
    let first_probe = first.clone();
    let second_probe = second.clone();
    let mut engine = Engine::new(client);
    engine.set_tool_call_dispatch_mode(ToolCallDispatchMode::OnToolCallComplete);
    engine.set_tool_execution_policy(ToolExecutionPolicy {
        pause_safe_boundary_timeout: Duration::from_millis(1),
        cancellation_request_timeout: Duration::from_millis(1),
        terminal_confirmation_timeout: Duration::from_millis(1),
    });
    engine.register_tool(first.definition());
    engine.register_tool(second.definition());
    engine.on_history_append(|item| match item {
        Item::ToolCall { call_id, .. } if call_id == "call_history_second" => {
            Err("durable append rejected".to_string())
        }
        _ => Ok(()),
    });

    let run = tokio::spawn(async move {
        let mut history = History::new();
        let output = engine.run(&mut history, "run").await;
        (output, history)
    });
    tx.send(Ok(Event::tool_use_start(
        0,
        "call_history_first",
        "history_first",
    )))
    .unwrap();
    tx.send(Ok(Event::tool_input_delta(0, r#"{}"#))).unwrap();
    tx.send(Ok(Event::tool_use_stop(0))).unwrap();
    tokio::time::timeout(Duration::from_secs(1), first_probe.started.notified())
        .await
        .expect("first side effect starts");
    tx.send(Ok(Event::tool_use_start(
        1,
        "call_history_second",
        "history_second",
    )))
    .unwrap();
    tx.send(Ok(Event::tool_input_delta(1, r#"{}"#))).unwrap();
    tx.send(Ok(Event::tool_use_stop(1))).unwrap();
    drop(tx);

    let (output, history) = run.await.unwrap();
    assert!(matches!(
        output.result,
        EngineRunExit::Interrupted(RunInterruptionReason::Unexpected(
            EngineError::HistoryAppend(ref message)
        )) if message == "durable append rejected"
    ));
    assert_eq!(first_probe.starts.load(Ordering::SeqCst), 1);
    assert_eq!(second_probe.starts.load(Ordering::SeqCst), 0);
    assert!(history.iter().any(|entry| matches!(
        &entry.item,
        Item::ToolResult {
            call_id,
            disposition: ToolResultDisposition::OutcomeUnknown,
            ..
        } if call_id == "call_history_first"
    )));
}

#[tokio::test]
async fn persisted_started_call_is_closed_unknown_and_never_resumed() {
    let (client, tx) = ControlledStreamClient::new(ToolCallCompletionSupport::PerBlock);
    let tool = SlowTool::new("must_not_resume_started", 0);
    let probe = tool.clone();
    let mut engine = Engine::new(client);
    engine.set_max_turns(Some(1));
    engine.register_tool(tool.definition());
    let mut history = History::from_items(vec![
        Item::user_message("run"),
        Item::tool_call_json(
            "call_started_before_restore",
            "must_not_resume_started",
            serde_json::json!({}),
        )
        .with_tool_execution_metadata(
            0,
            Some("restored-batch:call_started_before_restore".to_string()),
        )
        .with_status(agen::llm_client::ItemStatus::InProgress),
    ]);

    let run = tokio::spawn(async move {
        let output = engine.resume(&mut history).await;
        (output, history)
    });
    tx.send(Ok(Event::Status(StatusEvent {
        status: ResponseStatus::Completed,
    })))
    .unwrap();
    drop(tx);
    let (_output, history) = run.await.unwrap();

    assert_eq!(probe.call_count(), 0);
    assert!(history.iter().any(|entry| matches!(
        &entry.item,
        Item::ToolResult {
            call_id,
            disposition: ToolResultDisposition::OutcomeUnknown,
            ..
        } if call_id == "call_started_before_restore"
    )));
}

#[tokio::test]
async fn rejected_synthetic_result_commit_restores_as_non_runnable() {
    struct SyntheticDenial;

    #[async_trait]
    impl Interceptor for SyntheticDenial {
        fn supports_early_tool_dispatch(&self) -> bool {
            true
        }

        async fn pre_tool_call(
            &self,
            info: &mut ToolCallInfo<'_>,
        ) -> InterceptorResult<PreToolAction> {
            Ok(PreToolAction::SyntheticResult(ToolResult::error(
                &info.call.id,
                "permission denied",
            )))
        }
    }

    let client = MockLlmClient::with_responses(vec![
        vec![
            Event::tool_use_start(0, "call_denied_restore", "denied_restore"),
            Event::tool_input_delta(0, r#"{}"#),
            Event::tool_use_stop(0),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ],
        vec![
            Event::text_delta(0, "restored safely"),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ],
    ])
    .with_completion_support(ToolCallCompletionSupport::PerBlock);
    let tool = SlowTool::new("denied_restore", 0);
    let probe = tool.clone();
    let reject_once = Arc::new(AtomicUsize::new(1));
    let mut engine = Engine::new(client);
    engine.set_tool_call_dispatch_mode(ToolCallDispatchMode::OnToolCallComplete);
    engine.set_interceptor(SyntheticDenial);
    engine.register_tool(tool.definition());
    let reject_result = reject_once.clone();
    engine.on_history_append(move |item| {
        if matches!(item, Item::ToolResult { call_id, .. } if call_id == "call_denied_restore")
            && reject_result.swap(0, Ordering::SeqCst) == 1
        {
            return Err("injected synthetic result commit failure".to_string());
        }
        Ok(())
    });
    let mut history = History::new();

    let output = engine.run(&mut history, "run denied tool").await;
    assert!(matches!(
        output.result,
        EngineRunExit::Interrupted(RunInterruptionReason::Unexpected(
            EngineError::HistoryAppend(ref message)
        )) if message == "injected synthetic result commit failure"
    ));
    assert_eq!(probe.call_count(), 0);
    assert!(history.items().any(|item| matches!(
        item,
        Item::ToolCall {
            call_id,
            execution_id: Some(_),
            status: Some(agen::llm_client::ItemStatus::InProgress),
            ..
        } if call_id == "call_denied_restore"
    )));
    assert!(!history.items().any(|item| matches!(
        item,
        Item::ToolResult { call_id, .. } if call_id == "call_denied_restore"
    )));

    let mut engine = output.engine;
    let resumed = engine.resume(&mut history).await;
    assert!(matches!(resumed, EngineRunExit::Finished));
    assert_eq!(
        probe.call_count(),
        0,
        "denied side effect must never run on restore"
    );
    assert!(history.items().any(|item| matches!(
        item,
        Item::ToolResult {
            call_id,
            disposition: ToolResultDisposition::OutcomeUnknown,
            ..
        } if call_id == "call_denied_restore"
    )));
}

#[tokio::test]
async fn abort_during_early_admission_commits_synthetic_terminal() {
    struct AbortAdmission;

    #[async_trait]
    impl Interceptor for AbortAdmission {
        fn supports_early_tool_dispatch(&self) -> bool {
            true
        }

        async fn pre_tool_call(
            &self,
            _info: &mut ToolCallInfo<'_>,
        ) -> InterceptorResult<PreToolAction> {
            Ok(PreToolAction::Abort("denied after completion".to_string()))
        }
    }

    let (client, tx) = ControlledStreamClient::new(ToolCallCompletionSupport::PerBlock);
    let tool = SlowTool::new("must_not_run_aborted", 0);
    let probe = tool.clone();
    let mut engine = Engine::new(client);
    engine.set_tool_call_dispatch_mode(ToolCallDispatchMode::OnToolCallComplete);
    engine.set_interceptor(AbortAdmission);
    engine.register_tool(tool.definition());
    let run = tokio::spawn(async move {
        let mut history = History::new();
        let output = engine.run(&mut history, "run").await;
        (output, history)
    });

    tx.send(Ok(Event::tool_use_start(
        0,
        "call_aborted_admission",
        "must_not_run_aborted",
    )))
    .unwrap();
    tx.send(Ok(Event::tool_input_delta(0, r#"{}"#))).unwrap();
    tx.send(Ok(Event::tool_use_stop(0))).unwrap();
    drop(tx);
    let (output, history) = run.await.unwrap();

    assert!(matches!(
        output.result,
        EngineRunExit::Interrupted(RunInterruptionReason::Unexpected(EngineError::Aborted(ref reason)))
            if reason == "denied after completion"
    ));
    assert_eq!(probe.call_count(), 0);
    assert!(history.iter().any(|entry| matches!(
        &entry.item,
        Item::ToolResult {
            call_id,
            summary,
            ..
        } if call_id == "call_aborted_admission" && summary.contains("denied after completion")
    )));
}

#[tokio::test]
async fn malformed_completed_arguments_commit_error_without_executing_tool() {
    let (client, tx) = ControlledStreamClient::new(ToolCallCompletionSupport::PerBlock);
    let tool = SlowTool::new("must_not_run", 0);
    let probe = tool.clone();
    let mut engine = Engine::new(client);
    engine.set_max_turns(Some(1));
    engine.set_tool_call_dispatch_mode(ToolCallDispatchMode::OnToolCallComplete);
    engine.register_tool(tool.definition());
    let run = tokio::spawn(async move {
        let mut history = History::new();
        let output = engine.run(&mut history, "run").await;
        (output, history)
    });

    tx.send(Ok(Event::tool_use_start(
        0,
        "call_malformed",
        "must_not_run",
    )))
    .unwrap();
    tx.send(Ok(Event::tool_input_delta(0, r#"{"broken":"#)))
        .unwrap();
    tx.send(Ok(Event::tool_use_stop(0))).unwrap();
    tx.send(Ok(Event::Status(StatusEvent {
        status: ResponseStatus::Completed,
    })))
    .unwrap();
    drop(tx);

    let (_output, history) = run.await.unwrap();
    assert_eq!(probe.call_count(), 0);
    assert!(history.iter().any(|entry| matches!(
        &entry.item,
        Item::ToolResult {
            call_id,
            summary,
            ..
        } if call_id == "call_malformed" && summary.contains("complete JSON object")
    )));
}

#[tokio::test]
async fn pause_during_early_execution_drains_result_and_resume_does_not_rerun() {
    let (client, tx) = ControlledStreamClient::new(ToolCallCompletionSupport::PerBlock);
    let tool = BarrierTool::new("barrier_pause");
    let probe = tool.clone();
    let mut engine = Engine::new(client);
    engine.set_tool_call_dispatch_mode(ToolCallDispatchMode::OnToolCallComplete);
    engine.register_tool(tool.definition());
    let pause = engine.pause_sender();

    let run = tokio::spawn(async move {
        let mut history = History::new();
        let output = engine.run(&mut history, "run").await;
        (output, history)
    });
    tx.send(Ok(Event::tool_use_start(0, "call_pause", "barrier_pause")))
        .unwrap();
    tx.send(Ok(Event::tool_input_delta(0, r#"{}"#))).unwrap();
    tx.send(Ok(Event::tool_use_stop(0))).unwrap();
    tokio::time::timeout(Duration::from_secs(1), probe.started.notified())
        .await
        .expect("tool starts before pause");
    pause.send(()).await.unwrap();
    probe.release.notify_one();
    drop(tx);

    let (output, mut history) = run.await.unwrap();
    assert!(matches!(output.result, EngineRunExit::Paused));
    assert!(history.iter().any(|entry| matches!(
        &entry.item,
        Item::ToolResult { call_id, .. } if call_id == "call_pause"
    )));
    let mut engine = output.engine;
    let _ = engine.resume(&mut history).await;
    assert_eq!(probe.starts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn interrupted_stream_after_early_start_terminalizes_without_continuation_or_reexecution() {
    let (client, tx) = ControlledStreamClient::new(ToolCallCompletionSupport::PerBlock);
    let tool = BarrierTool::new("barrier_interrupted");
    let probe = tool.clone();
    let mut engine = Engine::new(client);
    engine.set_tool_call_dispatch_mode(ToolCallDispatchMode::OnToolCallComplete);
    engine.register_tool(tool.definition());

    let run = tokio::spawn(async move {
        let mut history = History::new();
        let output = engine.run(&mut history, "run").await;
        (output, history)
    });
    tx.send(Ok(Event::tool_use_start(
        0,
        "call_interrupted",
        "barrier_interrupted",
    )))
    .unwrap();
    tx.send(Ok(Event::tool_input_delta(0, r#"{}"#))).unwrap();
    tx.send(Ok(Event::tool_use_stop(0))).unwrap();
    tokio::time::timeout(Duration::from_secs(1), probe.started.notified())
        .await
        .expect("tool starts before stream interruption");
    tx.send(Err(ClientError::Api {
        status: None,
        code: Some("connection_lost".to_string()),
        message: "connection lost".to_string(),
        retry_after: None,
    }))
    .unwrap();
    probe.release.notify_one();
    drop(tx);

    let (output, mut history) = run.await.unwrap();
    assert!(matches!(
        output.result,
        EngineRunExit::Interrupted(RunInterruptionReason::Unexpected(EngineError::Client(
            ClientError::Api {
                code: Some(ref code),
                ..
            }
        ))) if code == "early_tool_stream_interrupted"
    ));
    assert_eq!(probe.starts.load(Ordering::SeqCst), 1);
    assert_eq!(
        history
            .iter()
            .filter(|entry| matches!(&entry.item, Item::ToolCall { call_id, .. } if call_id == "call_interrupted"))
            .count(),
        1
    );
    assert_eq!(
        history
            .iter()
            .filter(|entry| matches!(&entry.item, Item::ToolResult { call_id, .. } if call_id == "call_interrupted"))
            .count(),
        1
    );

    let mut engine = output.engine;
    let _ = engine.resume(&mut history).await;
    assert_eq!(
        probe.starts.load(Ordering::SeqCst),
        1,
        "terminalized early calls must not be resumed"
    );
}

#[tokio::test]
async fn clean_eof_without_provider_completion_after_early_start_stops_without_continuation() {
    let (client, tx) = ControlledStreamClient::new(ToolCallCompletionSupport::PerBlock);
    let client_probe = client.clone();
    let tool = BarrierTool::new("barrier_clean_eof");
    let probe = tool.clone();
    let mut engine = Engine::new(client);
    engine.set_tool_call_dispatch_mode(ToolCallDispatchMode::OnToolCallComplete);
    engine.register_tool(tool.definition());

    let run = tokio::spawn(async move {
        let mut history = History::new();
        let output = engine.run(&mut history, "run").await;
        (output, history)
    });
    tx.send(Ok(Event::tool_use_start(
        0,
        "call_clean_eof",
        "barrier_clean_eof",
    )))
    .unwrap();
    tx.send(Ok(Event::tool_input_delta(0, r#"{}"#))).unwrap();
    tx.send(Ok(Event::tool_use_stop(0))).unwrap();
    tokio::time::timeout(Duration::from_secs(1), probe.started.notified())
        .await
        .expect("tool starts before clean transport EOF");
    probe.release.notify_one();
    drop(tx);

    let (output, history) = run.await.unwrap();
    assert!(matches!(
        output.result,
        EngineRunExit::Interrupted(RunInterruptionReason::Unexpected(EngineError::Client(
            ClientError::Api {
                code: Some(ref code),
                ..
            }
        ))) if code == "early_tool_stream_interrupted"
    ));
    assert_eq!(
        client_probe.stream_count(),
        1,
        "must not open a continuation request"
    );
    assert_eq!(probe.starts.load(Ordering::SeqCst), 1);
    assert_eq!(
        history
            .items()
            .filter(|item| matches!(item, Item::ToolResult { call_id, .. } if call_id == "call_clean_eof"))
            .count(),
        1
    );
}

#[tokio::test]
async fn unsupported_provider_visibly_defers_default_dispatch() {
    let (client, tx) = ControlledStreamClient::new(ToolCallCompletionSupport::ResponseComplete);
    let tool = BarrierTool::new("barrier_fallback");
    let probe = tool.clone();
    let mut engine = Engine::new(client);
    engine.set_max_turns(Some(1));
    engine.register_tool(tool.definition());
    let warnings = Arc::new(Mutex::new(Vec::new()));
    let warning_probe = warnings.clone();
    engine.on_warning(move |warning| warning_probe.lock().unwrap().push(warning.to_string()));
    let (observed_tx, mut observed_rx) = tokio::sync::mpsc::unbounded_channel();
    engine.on_stream_event(move |_, _, event| {
        if matches!(event, Event::Ping(_)) {
            let _ = observed_tx.send(());
        }
    });

    let run = tokio::spawn(async move {
        let mut history = History::new();
        let output = engine.run(&mut history, "run").await;
        (output, history)
    });
    tx.send(Ok(Event::tool_use_start(
        0,
        "call_fallback",
        "barrier_fallback",
    )))
    .unwrap();
    tx.send(Ok(Event::tool_input_delta(0, r#"{}"#))).unwrap();
    tx.send(Ok(Event::tool_use_stop(0))).unwrap();
    tx.send(Ok(Event::ping())).unwrap();
    observed_rx.recv().await.unwrap();
    assert_eq!(probe.starts.load(Ordering::SeqCst), 0);
    assert!(warnings.lock().unwrap().iter().any(|warning| {
        warning.contains("provider does not expose a trustworthy per-call completion boundary")
    }));

    drop(tx);
    tokio::time::timeout(Duration::from_secs(1), probe.started.notified())
        .await
        .expect("fallback starts tool only after response completion");
    probe.release.notify_one();
    let _ = run.await.unwrap();
}

#[tokio::test]
async fn deferred_dispatch_warning_fires_once_until_client_is_replaced() {
    let response = || {
        vec![
            Event::text_block_start(0),
            Event::text_delta(0, "done"),
            Event::text_block_stop(0, None),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ]
    };
    let client = MockLlmClient::with_responses(vec![response(), response(), response()]);
    let mut engine = Engine::new(client.clone());
    let mut history = History::new();
    let warnings = Arc::new(Mutex::new(Vec::new()));
    let warning_probe = warnings.clone();
    engine.on_warning(move |warning| warning_probe.lock().unwrap().push(warning.to_string()));

    for _ in 0..2 {
        let output = engine.run(&mut history, "run").await;
        assert!(matches!(output.result, EngineRunExit::Finished));
        engine = output.engine.unlock();
    }
    assert_eq!(
        warnings
            .lock()
            .unwrap()
            .iter()
            .filter(|warning| warning.contains("per-call completion boundary"))
            .count(),
        1,
        "deferral warning fires once for the loaded configuration, not per request"
    );

    engine.replace_client(client);
    let output = engine.run(&mut history, "run").await;
    assert!(matches!(output.result, EngineRunExit::Finished));
    let _ = output.engine;
    assert_eq!(
        warnings
            .lock()
            .unwrap()
            .iter()
            .filter(|warning| warning.contains("per-call completion boundary"))
            .count(),
        2,
        "loading a new client re-arms the deferral warning"
    );
}

/// Verify that multiple tools are executed in parallel
///
/// If each tool takes 100ms, sequential execution would take 300ms+,
/// but parallel execution should complete in about 100ms.
#[tokio::test]
async fn test_parallel_tool_execution() {
    // Event sequence containing 3 tool calls
    let events = vec![
        Event::tool_use_start(0, "call_1", "slow_tool_1"),
        Event::tool_input_delta(0, r#"{}"#),
        Event::tool_use_stop(0),
        Event::tool_use_start(1, "call_2", "slow_tool_2"),
        Event::tool_input_delta(1, r#"{}"#),
        Event::tool_use_stop(1),
        Event::tool_use_start(2, "call_3", "slow_tool_3"),
        Event::tool_input_delta(2, r#"{}"#),
        Event::tool_use_stop(2),
        Event::Status(StatusEvent {
            status: ResponseStatus::Completed,
        }),
    ];

    let client = MockLlmClient::with_responses(vec![
        events,
        vec![
            Event::text_block_start(0),
            Event::text_delta(0, "Done"),
            Event::text_block_stop(0, None),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ],
    ]);
    let mut engine = Engine::new(client);
    let mut history: History = History::new();
    let tool1 = SlowTool::new("slow_tool_1", 100);
    let tool2 = SlowTool::new("slow_tool_2", 100);
    let tool3 = SlowTool::new("slow_tool_3", 100);

    let tool1_clone = tool1.clone();
    let tool2_clone = tool2.clone();
    let tool3_clone = tool3.clone();

    engine.register_tool(tool1.definition());
    engine.register_tool(tool2.definition());
    engine.register_tool(tool3.definition());

    let start = Instant::now();
    // Mutable::run consumes self, returns (Locked, EngineResult)
    let _result = engine.run(&mut history, "Run all tools").await;
    let elapsed = start.elapsed();

    // Verify all tools were called
    assert_eq!(tool1_clone.call_count(), 1, "Tool 1 should be called once");
    assert_eq!(tool2_clone.call_count(), 1, "Tool 2 should be called once");
    assert_eq!(tool3_clone.call_count(), 1, "Tool 3 should be called once");

    // Parallel execution should complete in under 200ms (sequential would be 300ms+)
    // Using 250ms as threshold with margin
    assert!(
        elapsed < Duration::from_millis(250),
        "Parallel execution should complete in ~100ms, but took {:?}",
        elapsed
    );

    println!("Parallel execution completed in {:?}", elapsed);
}

#[tokio::test]
async fn completed_results_commit_before_publish_without_waiting_for_siblings() {
    let client = MockLlmClient::with_responses(vec![
        vec![
            Event::tool_use_start(0, "call_slow", "slow_first"),
            Event::tool_input_delta(0, r#"{}"#),
            Event::tool_use_stop(0),
            Event::tool_use_start(1, "call_fast", "fast_second"),
            Event::tool_input_delta(1, r#"{}"#),
            Event::tool_use_stop(1),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ],
        vec![
            Event::text_block_start(0),
            Event::text_delta(0, "Done"),
            Event::text_block_stop(0, None),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ],
    ]);
    let client_probe = client.clone();
    let mut engine = Engine::new(client);
    engine.register_tool(SlowTool::new("slow_first", 100).definition());
    engine.register_tool(SlowTool::new("fast_second", 5).definition());

    let observed = Arc::new(Mutex::new(Vec::<String>::new()));
    let published = observed.clone();
    engine.on_tool_result(move |result| {
        published
            .lock()
            .unwrap()
            .push(format!("publish:{}", result.tool_use_id));
    });

    let committed = observed.clone();
    let mut annotate = move |item: &Item| {
        if let Item::ToolResult { call_id, .. } = item {
            committed.lock().unwrap().push(format!("commit:{call_id}"));
        }
        Ok(())
    };
    let mut history = History::new();
    let _ = engine
        .run_with_annotation(&mut history, "run both", &mut annotate)
        .await;
    observed.lock().unwrap().push("run-returned".to_string());

    assert_eq!(
        observed.lock().unwrap().as_slice(),
        [
            "commit:call_fast",
            "publish:call_fast",
            "commit:call_slow",
            "publish:call_slow",
            "run-returned",
        ]
    );

    let committed_order: Vec<_> = history
        .iter()
        .filter_map(|entry| match &entry.item {
            Item::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(committed_order, ["call_fast", "call_slow"]);

    let requests = client_probe.requests();
    let projected_order: Vec<_> = requests[1]
        .items
        .iter()
        .filter_map(|item| match item {
            Item::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(projected_order, ["call_slow", "call_fast"]);
}

#[tokio::test]
async fn cancellation_preserves_completed_results_and_resume_skips_them() {
    let client = MockLlmClient::with_responses(vec![
        vec![
            Event::tool_use_start(0, "call_hang", "hang_once"),
            Event::tool_input_delta(0, r#"{}"#),
            Event::tool_use_stop(0),
            Event::tool_use_start(1, "call_fast_a", "fast_a"),
            Event::tool_input_delta(1, r#"{}"#),
            Event::tool_use_stop(1),
            Event::tool_use_start(2, "call_fast_b", "fast_b"),
            Event::tool_input_delta(2, r#"{}"#),
            Event::tool_use_stop(2),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ],
        vec![
            Event::text_block_start(0),
            Event::text_delta(0, "Recovered"),
            Event::text_block_stop(0, None),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ],
    ]);
    let mut engine = Engine::new(client);
    let hanging = FirstAttemptHangsTool::new();
    let fast_a = SlowTool::new("fast_a", 1);
    let fast_b = SlowTool::new("fast_b", 2);
    engine.register_tool(hanging.definition());
    engine.register_tool(fast_a.definition());
    engine.register_tool(fast_b.definition());

    let cancel = engine.cancel_sender();
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel.send(()).await.unwrap();
    });
    let mut history = History::new();
    let output = engine.run(&mut history, "start").await;
    let mut engine = output.engine;
    cancel_task.await.unwrap();

    let completed_before_resume = history
        .iter()
        .filter(|entry| {
            matches!(
                &entry.item,
                Item::ToolResult { call_id, .. }
                    if call_id == "call_fast_a" || call_id == "call_fast_b"
            )
        })
        .count();
    let unknown_before_resume = history
        .iter()
        .filter(|entry| {
            matches!(
                &entry.item,
                Item::ToolResult {
                    call_id,
                    disposition: ToolResultDisposition::OutcomeUnknown,
                    ..
                } if call_id == "call_hang"
            )
        })
        .count();
    assert_eq!(completed_before_resume, 2);
    assert_eq!(unknown_before_resume, 1);
    assert_eq!(fast_a.call_count(), 1);
    assert_eq!(fast_b.call_count(), 1);
    assert_eq!(hanging.call_count(), 1);

    let _ = engine.resume(&mut history).await;

    assert_eq!(
        fast_a.call_count(),
        1,
        "completed call must not be re-executed"
    );
    assert_eq!(
        fast_b.call_count(),
        1,
        "completed call must not be re-executed"
    );
    assert_eq!(
        hanging.call_count(),
        1,
        "OutcomeUnknown is terminal and must not be re-executed"
    );
    let completed_after_resume = history
        .iter()
        .filter(|entry| {
            matches!(
                &entry.item,
                Item::ToolResult { call_id, .. }
                    if call_id == "call_fast_a" || call_id == "call_fast_b"
            )
        })
        .count();
    assert_eq!(completed_after_resume, 2);
    assert_eq!(
        history
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.item,
                    Item::ToolResult {
                        call_id,
                        disposition: ToolResultDisposition::OutcomeUnknown,
                        ..
                    } if call_id == "call_hang"
                )
            })
            .count(),
        1
    );
}

#[tokio::test]
async fn cooperative_cancellation_commits_bounded_terminal_output() {
    let client = MockLlmClient::with_responses(vec![vec![
        Event::tool_use_start(0, "call_cooperative", "cooperative"),
        Event::tool_input_delta(0, r#"{}"#),
        Event::tool_use_stop(0),
        Event::Status(StatusEvent {
            status: ResponseStatus::Completed,
        }),
    ]]);
    let mut engine = Engine::new(client);
    let tool = CooperativeCancelTool::new();
    engine.register_tool(tool.definition());
    let observed = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let published = observed.clone();
    engine.on_tool_result(move |_| published.lock().unwrap().push("published"));
    let committed = observed.clone();
    let mut annotate = move |item: &Item| {
        if matches!(item, Item::ToolResult { .. }) {
            committed.lock().unwrap().push("committed");
        }
        Ok(())
    };

    let cancel = engine.cancel_sender();
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel.send(()).await.unwrap();
    });
    let mut history = History::new();
    let output = engine
        .run_with_annotation(&mut history, "start", &mut annotate)
        .await;
    observed.lock().unwrap().push("run-returned");
    cancel_task.await.unwrap();

    assert_eq!(
        observed.lock().unwrap().as_slice(),
        ["committed", "published", "run-returned"]
    );
    assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
    let terminal: Vec<_> = history
        .iter()
        .filter_map(|entry| match &entry.item {
            Item::ToolResult {
                call_id,
                disposition,
                content,
                ..
            } if call_id == "call_cooperative" => Some((*disposition, content.as_deref())),
            _ => None,
        })
        .collect();
    assert_eq!(terminal.len(), 1);
    assert_eq!(terminal[0].0, ToolResultDisposition::Cancelled);
    assert_eq!(
        terminal[0].1,
        Some("stdout before cancellation\nstderr before cancellation")
    );
    assert!(matches!(
        output.result,
        agen::EngineRunExit::Interrupted(agen::RunInterruptionReason::Cancelled)
    ));
}

#[tokio::test]
async fn pause_waits_for_started_tool_terminal_without_cancelling_provider() {
    let client = MockLlmClient::with_responses(vec![vec![
        Event::tool_use_start(0, "call_safe_pause", "safe_pause"),
        Event::tool_input_delta(0, r#"{}"#),
        Event::tool_use_stop(0),
        Event::Status(StatusEvent {
            status: ResponseStatus::Completed,
        }),
    ]]);
    let mut engine = Engine::new(client);
    let tool = SafePauseTool::new();
    engine.register_tool(tool.definition());

    let pause = engine.pause_sender();
    let calls = Arc::clone(&tool.calls);
    let release = Arc::clone(&tool.release);
    let control = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(1), async {
            while calls.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("tool execution starts");
        pause.send(()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        release.notify_one();
    });

    let started_at = std::time::Instant::now();
    let mut history = History::new();
    let output = engine.run(&mut history, "pause safely").await;
    control.await.unwrap();

    assert!(started_at.elapsed() >= Duration::from_millis(50));
    assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
    assert_eq!(tool.cancellations.load(Ordering::SeqCst), 0);
    assert!(matches!(output.result, agen::EngineRunExit::Paused));
    assert!(history.iter().any(|entry| matches!(
        &entry.item,
        Item::ToolResult {
            call_id,
            disposition: ToolResultDisposition::Success,
            ..
        } if call_id == "call_safe_pause"
    )));
}

#[tokio::test]
async fn pause_escalates_to_explicit_cancel_and_confirm_after_safe_boundary_deadline() {
    let client = MockLlmClient::with_responses(vec![vec![
        Event::tool_use_start(0, "call_pause_cancel", "cooperative"),
        Event::tool_input_delta(0, r#"{}"#),
        Event::tool_use_stop(0),
        Event::Status(StatusEvent {
            status: ResponseStatus::Completed,
        }),
    ]]);
    let mut engine = Engine::new(client);
    engine.set_tool_execution_policy(ToolExecutionPolicy {
        pause_safe_boundary_timeout: Duration::from_millis(20),
        cancellation_request_timeout: Duration::from_millis(50),
        terminal_confirmation_timeout: Duration::from_millis(100),
    });
    let tool = CooperativeCancelTool::new();
    engine.register_tool(tool.definition());

    let pause = engine.pause_sender();
    let calls = Arc::clone(&tool.calls);
    let control = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(1), async {
            while calls.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("tool execution starts");
        pause.send(()).await.unwrap();
    });

    let mut history = History::new();
    let output = engine.run(&mut history, "pause with escalation").await;
    control.await.unwrap();

    assert!(matches!(output.result, agen::EngineRunExit::Paused));
    assert!(history.iter().any(|entry| matches!(
        &entry.item,
        Item::ToolResult {
            call_id,
            disposition: ToolResultDisposition::Cancelled,
            ..
        } if call_id == "call_pause_cancel"
    )));
}

#[tokio::test]
async fn cancellation_completion_race_commits_one_terminal_output() {
    for iteration in 0..24u64 {
        let client = MockLlmClient::with_responses(vec![
            vec![
                Event::tool_use_start(0, "call_racy", "racy"),
                Event::tool_input_delta(0, r#"{}"#),
                Event::tool_use_stop(0),
                Event::Status(StatusEvent {
                    status: ResponseStatus::Completed,
                }),
            ],
            vec![Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            })],
        ]);
        let mut engine = Engine::new(client);
        let delay = 2 + iteration % 3;
        let tool = SlowTool::new("racy", delay);
        engine.register_tool(tool.definition());
        let cancel = engine.cancel_sender();
        let cancel_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            let _ = cancel.send(()).await;
        });

        let mut history = History::new();
        let _ = engine.run(&mut history, "race").await;
        cancel_task.await.unwrap();
        let terminal_count = history
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.item,
                    Item::ToolResult { call_id, .. } if call_id == "call_racy"
                )
            })
            .count();
        assert_eq!(terminal_count, 1, "iteration {iteration}");
        assert_eq!(tool.call_count(), 1, "iteration {iteration}");
    }
}

#[tokio::test]
async fn tool_result_commit_failure_prevents_publication() {
    let client = MockLlmClient::with_responses(vec![vec![
        Event::tool_use_start(0, "call_fast", "fast"),
        Event::tool_input_delta(0, r#"{}"#),
        Event::tool_use_stop(0),
        Event::Status(StatusEvent {
            status: ResponseStatus::Completed,
        }),
    ]]);
    let mut engine = Engine::new(client);
    engine.register_tool(SlowTool::new("fast", 1).definition());

    let published = Arc::new(AtomicUsize::new(0));
    let published_probe = published.clone();
    engine.on_tool_result(move |_| {
        published_probe.fetch_add(1, Ordering::SeqCst);
    });

    let mut history = History::new();
    let mut reject_tool_result = |item: &Item| {
        if matches!(item, Item::ToolResult { .. }) {
            Err("session log unavailable".to_string())
        } else {
            Ok(())
        }
    };
    let _ = engine
        .run_with_annotation(&mut history, "start", &mut reject_tool_result)
        .await;

    assert_eq!(published.load(Ordering::SeqCst), 0);
    assert!(
        history
            .iter()
            .all(|entry| !matches!(entry.item, Item::ToolResult { .. }))
    );
}

#[tokio::test]
async fn test_tool_execution_context_order_and_batch_id() {
    let client = MockLlmClient::with_responses(vec![
        vec![
            Event::tool_use_start(0, "call_a", "record_a"),
            Event::tool_input_delta(0, r#"{}"#),
            Event::tool_use_stop(0),
            Event::tool_use_start(1, "call_b", "record_b"),
            Event::tool_input_delta(1, r#"{}"#),
            Event::tool_use_stop(1),
            Event::tool_use_start(2, "call_c", "record_c"),
            Event::tool_input_delta(2, r#"{}"#),
            Event::tool_use_stop(2),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ],
        vec![
            Event::text_block_start(0),
            Event::text_delta(0, "Done"),
            Event::text_block_stop(0, None),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ],
    ]);
    let mut engine = Engine::new(client);
    let mut history: History = History::new();
    let contexts = Arc::new(Mutex::new(Vec::new()));

    engine.register_tool(ContextRecordingTool::new("record_a", contexts.clone()).definition());
    engine.register_tool(ContextRecordingTool::new("record_b", contexts.clone()).definition());
    engine.register_tool(ContextRecordingTool::new("record_c", contexts.clone()).definition());

    let _ = engine.run(&mut history, "record contexts").await;

    let mut contexts = contexts.lock().unwrap().clone();
    contexts.sort_by_key(|ctx| ctx.call_index);

    assert_eq!(contexts.len(), 3);
    assert_eq!(contexts[0].call_id, "call_a");
    assert_eq!(contexts[0].call_index, 0);
    assert_eq!(contexts[1].call_id, "call_b");
    assert_eq!(contexts[1].call_index, 1);
    assert_eq!(contexts[2].call_id, "call_c");
    assert_eq!(contexts[2].call_index, 2);
    assert_eq!(contexts[0].batch_id, contexts[1].batch_id);
    assert_eq!(contexts[1].batch_id, contexts[2].batch_id);
}

#[tokio::test]
async fn test_tool_execution_context_batch_id_changes_between_batches() {
    let client = MockLlmClient::with_responses(vec![
        vec![
            Event::tool_use_start(0, "call_first", "record"),
            Event::tool_input_delta(0, r#"{}"#),
            Event::tool_use_stop(0),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ],
        vec![
            Event::tool_use_start(0, "call_second", "record"),
            Event::tool_input_delta(0, r#"{}"#),
            Event::tool_use_stop(0),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ],
        vec![
            Event::text_block_start(0),
            Event::text_delta(0, "Done"),
            Event::text_block_stop(0, None),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ],
    ]);
    let mut engine = Engine::new(client);
    let mut history: History = History::new();
    let contexts = Arc::new(Mutex::new(Vec::new()));

    engine.register_tool(ContextRecordingTool::new("record", contexts.clone()).definition());

    let _ = engine.run(&mut history, "record batches").await;

    let contexts = contexts.lock().unwrap().clone();
    assert_eq!(contexts.len(), 2);
    assert_eq!(contexts[0].call_id, "call_first");
    assert_eq!(contexts[0].call_index, 0);
    assert_eq!(contexts[1].call_id, "call_second");
    assert_eq!(contexts[1].call_index, 0);
    assert_ne!(contexts[0].batch_id, contexts[1].batch_id);
}

#[tokio::test]
async fn test_tool_execution_context_for_skipped_and_synthetic_paths() {
    let client = MockLlmClient::with_responses(vec![
        vec![
            Event::tool_use_start(0, "call_run", "record"),
            Event::tool_input_delta(0, r#"{}"#),
            Event::tool_use_stop(0),
            Event::tool_use_start(1, "call_skip", "skip_tool"),
            Event::tool_input_delta(1, r#"{}"#),
            Event::tool_use_stop(1),
            Event::tool_use_start(2, "call_synth", "synthetic_tool"),
            Event::tool_input_delta(2, r#"{}"#),
            Event::tool_use_stop(2),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ],
        vec![
            Event::text_block_start(0),
            Event::text_delta(0, "Done"),
            Event::text_block_stop(0, None),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ],
    ]);
    let mut engine = Engine::new(client);
    let mut history: History = History::new();
    let executed_contexts = Arc::new(Mutex::new(Vec::new()));
    let pre_contexts = Arc::new(Mutex::new(Vec::new()));
    let post_contexts = Arc::new(Mutex::new(Vec::new()));

    engine
        .register_tool(ContextRecordingTool::new("record", executed_contexts.clone()).definition());
    engine.register_tool(
        ContextRecordingTool::new("skip_tool", executed_contexts.clone()).definition(),
    );
    engine.register_tool(
        ContextRecordingTool::new("synthetic_tool", executed_contexts.clone()).definition(),
    );

    struct ContextPolicy {
        pre_contexts: Arc<Mutex<Vec<ToolExecutionContext>>>,
        post_contexts: Arc<Mutex<Vec<ToolExecutionContext>>>,
    }

    #[async_trait]
    impl Interceptor for ContextPolicy {
        async fn pre_tool_call(
            &self,
            info: &mut ToolCallInfo<'_, ()>,
        ) -> InterceptorResult<PreToolAction> {
            self.pre_contexts.lock().unwrap().push(info.context.clone());
            Ok(match info.call.name.as_str() {
                "skip_tool" => PreToolAction::Skip,
                "synthetic_tool" => PreToolAction::SyntheticResult(ToolResult::from_output(
                    &info.call.id,
                    ToolOutput::from("synthetic result".to_string()),
                )),
                _ => PreToolAction::Continue,
            })
        }

        async fn post_tool_call(
            &self,
            info: &ToolResultInfo<'_, ()>,
        ) -> InterceptorResult<PostToolAction> {
            self.post_contexts
                .lock()
                .unwrap()
                .push(info.context.clone());
            Ok(PostToolAction::Continue)
        }
    }

    engine.set_interceptor(ContextPolicy {
        pre_contexts: pre_contexts.clone(),
        post_contexts: post_contexts.clone(),
    });

    let _ = engine
        .run(&mut history, "record skipped and synthetic contexts")
        .await;

    let mut pre_contexts = pre_contexts.lock().unwrap().clone();
    pre_contexts.sort_by_key(|ctx| ctx.call_index);
    assert_eq!(pre_contexts.len(), 3);
    assert_eq!(pre_contexts[0].call_id, "call_run");
    assert_eq!(pre_contexts[0].call_index, 0);
    assert_eq!(pre_contexts[1].call_id, "call_skip");
    assert_eq!(pre_contexts[1].call_index, 1);
    assert_eq!(pre_contexts[2].call_id, "call_synth");
    assert_eq!(pre_contexts[2].call_index, 2);
    assert_eq!(pre_contexts[0].batch_id, pre_contexts[1].batch_id);
    assert_eq!(pre_contexts[1].batch_id, pre_contexts[2].batch_id);

    let executed_contexts = executed_contexts.lock().unwrap().clone();
    assert_eq!(executed_contexts.len(), 1);
    assert_eq!(executed_contexts[0].call_id, "call_run");
    assert_eq!(executed_contexts[0].call_index, 0);

    let mut post_contexts = post_contexts.lock().unwrap().clone();
    post_contexts.sort_by_key(|ctx| ctx.call_index);
    assert_eq!(post_contexts.len(), 2);
    assert_eq!(post_contexts[0].call_id, "call_run");
    assert_eq!(post_contexts[0].call_index, 0);
    assert_eq!(post_contexts[1].call_id, "call_synth");
    assert_eq!(post_contexts[1].call_index, 2);
    assert_eq!(post_contexts[0].batch_id, post_contexts[1].batch_id);
}

#[tokio::test]
async fn test_before_tool_call_skip() {
    let events = vec![
        Event::tool_use_start(0, "call_1", "allowed_tool"),
        Event::tool_input_delta(0, r#"{}"#),
        Event::tool_use_stop(0),
        Event::tool_use_start(1, "call_2", "blocked_tool"),
        Event::tool_input_delta(1, r#"{}"#),
        Event::tool_use_stop(1),
        Event::Status(StatusEvent {
            status: ResponseStatus::Completed,
        }),
    ];

    let client = MockLlmClient::new(events);
    let mut engine = Engine::new(client);
    let mut history: History = History::new();

    let allowed_tool = SlowTool::new("allowed_tool", 10);
    let blocked_tool = SlowTool::new("blocked_tool", 10);

    let allowed_clone = allowed_tool.clone();
    let blocked_clone = blocked_tool.clone();

    engine.register_tool(allowed_tool.definition());
    engine.register_tool(blocked_tool.definition());

    // Policy to skip "blocked_tool"
    struct BlockingPolicy;

    #[async_trait]
    impl Interceptor for BlockingPolicy {
        async fn pre_tool_call(
            &self,
            info: &mut ToolCallInfo<'_, ()>,
        ) -> InterceptorResult<PreToolAction> {
            Ok(if info.call.name == "blocked_tool" {
                PreToolAction::Skip
            } else {
                PreToolAction::Continue
            })
        }
    }

    engine.set_interceptor(BlockingPolicy);

    // Mutable::run consumes self, returns (Locked, EngineResult)
    let _result = engine.run(&mut history, "Test hook").await;

    // allowed_tool is called, but blocked_tool is not
    assert_eq!(
        allowed_clone.call_count(),
        1,
        "Allowed tool should be called"
    );
    assert_eq!(
        blocked_clone.call_count(),
        0,
        "Blocked tool should not be called"
    );
}

/// Hook: post_tool_call - verify that the committed terminal result is observed.
#[tokio::test]
async fn test_post_tool_call_observes_committed_result() {
    // Prepare responses for multiple requests
    let client = MockLlmClient::with_responses(vec![
        // First request: tool call
        vec![
            Event::tool_use_start(0, "call_1", "test_tool"),
            Event::tool_input_delta(0, r#"{}"#),
            Event::tool_use_stop(0),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ],
        // Second request: text response after receiving tool result
        vec![
            Event::text_block_start(0),
            Event::text_delta(0, "Done!"),
            Event::text_block_stop(0, None),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ],
    ]);

    let mut engine = Engine::new(client);
    let mut history: History = History::new();

    #[derive(Clone)]
    struct SimpleTool;

    #[async_trait]
    impl Tool for SimpleTool {
        async fn execute(
            &self,
            _: &str,
            _ctx: agen::tool::ToolExecutionContext,
        ) -> Result<ToolOutput, ToolError> {
            Ok("Original Result".to_string().into())
        }
    }

    fn simple_tool_definition() -> ToolDefinition {
        Arc::new(|| {
            let meta = ToolMeta::new("test_tool")
                .description("Test")
                .input_schema(serde_json::json!({}));
            (meta, Arc::new(SimpleTool) as Arc<dyn Tool>)
        })
    }

    engine.register_tool(simple_tool_definition());

    // Policy to observe the committed terminal result.
    struct ObservingPolicy {
        observed_content: Arc<std::sync::Mutex<Option<String>>>,
    }

    #[async_trait]
    impl Interceptor for ObservingPolicy {
        async fn post_tool_call(
            &self,
            info: &ToolResultInfo<'_, ()>,
        ) -> InterceptorResult<PostToolAction> {
            assert_eq!(info.invocation.phase, InterceptorPhase::PostToolCall);
            assert_eq!(
                info.invocation.call_id,
                Some(agen::InterceptorCallId::Tool(info.call.id.clone()))
            );
            assert!(matches!(
                info.history.last().map(|entry| &entry.item),
                Some(Item::ToolResult { call_id, .. }) if call_id == &info.call.id
            ));
            *self.observed_content.lock().unwrap() = Some(info.result.summary.clone());
            Ok(PostToolAction::Continue)
        }
    }

    let observed_content = Arc::new(std::sync::Mutex::new(None));
    engine.set_interceptor(ObservingPolicy {
        observed_content: observed_content.clone(),
    });

    // Mutable::run consumes self, returns (Locked, EngineResult)
    let result = engine.run(&mut history, "Test observation").await;

    assert!(
        matches!(result.result, agen::EngineRunExit::Finished),
        "Engine should complete"
    );

    // Verify the interceptor observed the exact committed result.
    let observed = observed_content.lock().unwrap().clone();
    assert_eq!(observed.as_deref(), Some("Original Result"));
    assert!(history.items().any(|item| matches!(
        item,
        Item::ToolResult { summary, .. } if summary == "Original Result"
    )));
}

/// Hook: pre_tool_call synthetic result - skipped tool gets an error result in history.
#[tokio::test]
async fn test_before_tool_call_synthetic_result_committed() {
    let events = vec![
        Event::tool_use_start(0, "call_1", "blocked_tool"),
        Event::tool_input_delta(0, r#"{}"#),
        Event::tool_use_stop(0),
        Event::Status(StatusEvent {
            status: ResponseStatus::Completed,
        }),
    ];

    let client = MockLlmClient::with_responses(vec![
        events,
        vec![
            Event::text_block_start(0),
            Event::text_delta(0, "Denied."),
            Event::text_block_stop(0, None),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ],
    ]);
    let mut engine = Engine::new(client);
    let mut history: History = History::new();
    let blocked_tool = SlowTool::new("blocked_tool", 10);
    let blocked_clone = blocked_tool.clone();
    engine.register_tool(blocked_tool.definition());

    struct SyntheticPolicy;

    #[async_trait]
    impl Interceptor for SyntheticPolicy {
        async fn pre_tool_call(
            &self,
            info: &mut ToolCallInfo<'_, ()>,
        ) -> InterceptorResult<PreToolAction> {
            Ok(PreToolAction::SyntheticResult(ToolResult::error(
                info.call.id.clone(),
                "permission denied",
            )))
        }
    }

    engine.set_interceptor(SyntheticPolicy);

    let _result = engine.run(&mut history, "Test synthetic result").await;

    assert_eq!(blocked_clone.call_count(), 0, "Blocked tool should not run");
    assert!(history.items().any(|item| matches!(
        item,
        agen::Item::ToolResult {
            call_id,
            summary,
            is_error: true,
            ..
        } if call_id == "call_1" && summary == "permission denied"
    )));
}

#[derive(Clone, Copy)]
enum InvalidIdentityMode {
    ContinuedCall,
    SyntheticResult,
}

struct InvalidIdentityPolicy(InvalidIdentityMode);

#[async_trait]
impl Interceptor for InvalidIdentityPolicy {
    async fn pre_tool_call(
        &self,
        info: &mut ToolCallInfo<'_, ()>,
    ) -> InterceptorResult<PreToolAction> {
        assert_eq!(info.invocation.phase, InterceptorPhase::PreToolCall);
        assert_eq!(
            info.invocation.call_id,
            Some(agen::InterceptorCallId::Tool("call_1".to_string()))
        );
        assert!(matches!(
            info.history.last().map(|entry| &entry.item),
            Some(Item::ToolCall { call_id, .. }) if call_id == "call_1"
        ));
        Ok(match self.0 {
            InvalidIdentityMode::ContinuedCall => {
                info.call.id = "different-call".to_string();
                PreToolAction::Continue
            }
            InvalidIdentityMode::SyntheticResult => PreToolAction::SyntheticResult(
                ToolResult::error("different-call", "invalid synthetic result"),
            ),
        })
    }
}

#[tokio::test]
async fn interceptor_cannot_change_tool_call_identity() {
    for mode in [
        InvalidIdentityMode::ContinuedCall,
        InvalidIdentityMode::SyntheticResult,
    ] {
        let client = MockLlmClient::new(vec![
            Event::tool_use_start(0, "call_1", "echo"),
            Event::tool_input_delta(0, r#"{}"#),
            Event::tool_use_stop(0),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ]);
        let mut engine = Engine::new(client);
        engine.register_tool(SlowTool::new("echo", 1).definition());
        engine.set_interceptor(InvalidIdentityPolicy(mode));
        let mut history = History::new();

        let result = engine.run(&mut history, "identity").await;
        let EngineRunExit::Interrupted(RunInterruptionReason::Unexpected(
            EngineError::Interceptor(failure),
        )) = result.result
        else {
            panic!("invalid tool identity must interrupt with a typed failure");
        };
        assert_eq!(failure.phase(), InterceptorPhase::PreToolCall);
        assert_eq!(
            failure.error().category(),
            InterceptorErrorCategory::ContractViolation
        );
        assert!(
            !history
                .items()
                .any(|item| matches!(item, Item::ToolResult { .. }))
        );
    }
}

#[tokio::test]
async fn post_tool_abort_commits_confirmed_result_before_stopping_run() {
    let client = MockLlmClient::new(vec![
        Event::tool_use_start(0, "call_confirmed", "confirmed"),
        Event::tool_input_delta(0, r#"{}"#),
        Event::tool_use_stop(0),
        Event::Status(StatusEvent {
            status: ResponseStatus::Completed,
        }),
    ]);
    let mut engine = Engine::new(client);
    let tool = SlowTool::new("confirmed", 1);
    engine.register_tool(tool.definition());

    let observed = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    struct AbortAfterResult {
        lifecycle: Arc<Mutex<Vec<&'static str>>>,
    }
    #[async_trait]
    impl Interceptor for AbortAfterResult {
        async fn post_tool_call(
            &self,
            _info: &ToolResultInfo<'_, ()>,
        ) -> InterceptorResult<PostToolAction> {
            self.lifecycle.lock().unwrap().push("post_tool_call");
            Ok(PostToolAction::Abort("policy stopped the run".to_string()))
        }
    }
    engine.set_interceptor(AbortAfterResult {
        lifecycle: observed.clone(),
    });

    let published = observed.clone();
    engine.on_tool_result(move |_| published.lock().unwrap().push("published"));
    let committed = observed.clone();
    let mut annotate = move |item: &Item| {
        if matches!(item, Item::ToolResult { .. }) {
            committed.lock().unwrap().push("committed");
        }
        Ok(())
    };

    let mut history = History::new();
    let output = engine
        .run_with_annotation(&mut history, "run confirmed tool", &mut annotate)
        .await;
    observed.lock().unwrap().push("run-returned");

    assert_eq!(tool.call_count(), 1);
    assert_eq!(
        observed.lock().unwrap().as_slice(),
        ["committed", "published", "post_tool_call", "run-returned"]
    );
    assert!(matches!(
        output.result,
        agen::EngineRunExit::Interrupted(agen::RunInterruptionReason::Unexpected(
            agen::EngineError::Aborted(ref reason)
        )) if reason == "policy stopped the run"
    ));
    let terminal: Vec<_> = history
        .iter()
        .filter_map(|entry| match &entry.item {
            Item::ToolResult {
                call_id,
                disposition,
                ..
            } if call_id == "call_confirmed" => Some(*disposition),
            _ => None,
        })
        .collect();
    assert_eq!(terminal, [ToolResultDisposition::Success]);
    assert!(!history.iter().any(|entry| matches!(
        &entry.item,
        Item::ToolResult {
            call_id,
            disposition: ToolResultDisposition::OutcomeUnknown,
            ..
        } if call_id == "call_confirmed"
    )));
}

#[derive(Clone, Copy)]
enum PostToolStopMode {
    Abort,
    Failure,
}

struct StopFirstParallelResult(PostToolStopMode);

#[async_trait]
impl Interceptor for StopFirstParallelResult {
    async fn post_tool_call(
        &self,
        info: &ToolResultInfo<'_, ()>,
    ) -> InterceptorResult<PostToolAction> {
        if info.call.id != "call_fast" {
            return Ok(PostToolAction::Continue);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
        match self.0 {
            PostToolStopMode::Abort => Ok(PostToolAction::Abort("stop parallel batch".to_string())),
            PostToolStopMode::Failure => Err(InterceptorError::new(
                InterceptorErrorCategory::Policy,
                "reject parallel batch",
            )),
        }
    }
}

#[tokio::test]
async fn post_tool_stop_terminalizes_started_parallel_siblings_before_returning() {
    for mode in [PostToolStopMode::Abort, PostToolStopMode::Failure] {
        let first_response = vec![
            Event::tool_use_start(0, "call_fast", "fast"),
            Event::tool_input_delta(0, r#"{}"#),
            Event::tool_use_stop(0),
            Event::tool_use_start(1, "call_ready", "ready"),
            Event::tool_input_delta(1, r#"{}"#),
            Event::tool_use_stop(1),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ];
        let second_response = vec![
            Event::text_block_start(0),
            Event::text_delta(0, "next run completed"),
            Event::text_block_stop(0, None),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ];
        let client = MockLlmClient::with_responses(vec![first_response, second_response]);
        let mut engine = Engine::new(client);
        engine.register_tool(SlowTool::new("fast", 0).definition());
        engine.register_tool(SlowTool::new("ready", 1).definition());
        engine.set_interceptor(StopFirstParallelResult(mode));
        let mut history = History::new();

        let output = engine.run(&mut history, "parallel stop").await;
        match mode {
            PostToolStopMode::Abort => assert!(matches!(
                output.result,
                EngineRunExit::Interrupted(RunInterruptionReason::Unexpected(
                    EngineError::Aborted(ref reason)
                )) if reason == "stop parallel batch"
            )),
            PostToolStopMode::Failure => assert!(matches!(
                output.result,
                EngineRunExit::Interrupted(RunInterruptionReason::Unexpected(
                    EngineError::Interceptor(ref failure)
                )) if failure.phase() == InterceptorPhase::PostToolCall
            )),
        }

        let terminal_ids: Vec<_> = history
            .iter()
            .filter_map(|entry| match &entry.item {
                Item::ToolResult { call_id, .. } => Some(call_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(terminal_ids.len(), 2);
        assert!(terminal_ids.contains(&"call_fast"));
        assert!(terminal_ids.contains(&"call_ready"));

        let mut engine = output.engine;
        let next = engine.run(&mut history, "next run").await;
        assert!(matches!(next, EngineRunExit::Finished));
    }
}

// The same policy barrier is exercised through the real response-complete,
// provider fallback, interceptor fallback, and early-dispatch engine paths.
#[derive(Clone, Copy, Debug)]
enum PolicyRoute {
    AfterResponse,
    ProviderFallback,
    InterceptorFallback,
    Early,
}

impl PolicyRoute {
    fn completion_support(self) -> ToolCallCompletionSupport {
        match self {
            Self::ProviderFallback => ToolCallCompletionSupport::ResponseComplete,
            _ => ToolCallCompletionSupport::PerBlock,
        }
    }

    fn configure(self, engine: &mut Engine<ControlledStreamClient>) {
        engine.set_max_turns(Some(1));
        if matches!(self, Self::AfterResponse) {
            engine.set_tool_call_dispatch_mode(ToolCallDispatchMode::AfterResponse);
        }
    }
}

struct NotifyOnDrop(Arc<tokio::sync::Notify>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[derive(Clone)]
struct PolicyBarrier {
    phase: InterceptorPhase,
    early_compatible: bool,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    invocations: Arc<AtomicUsize>,
    continues: Arc<AtomicUsize>,
    retired: Arc<tokio::sync::Notify>,
    // Enqueue from the policy's final poll, after select has polled signals.
    // This deterministically exercises the policy-completion/ownership race.
    signal_on_continue: Option<tokio::sync::mpsc::Sender<()>>,
}

impl PolicyBarrier {
    fn new(phase: InterceptorPhase, route: PolicyRoute) -> Self {
        Self {
            phase,
            early_compatible: !matches!(route, PolicyRoute::InterceptorFallback),
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            invocations: Arc::new(AtomicUsize::new(0)),
            continues: Arc::new(AtomicUsize::new(0)),
            retired: Arc::new(tokio::sync::Notify::new()),
            signal_on_continue: None,
        }
    }

    async fn wait(&self) {
        let _retired = NotifyOnDrop(self.retired.clone());
        self.invocations.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        self.release.notified().await;
        if let Some(signal) = &self.signal_on_continue {
            signal.try_send(()).unwrap();
        }
        self.continues.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl Interceptor for PolicyBarrier {
    fn supports_early_tool_dispatch(&self) -> bool {
        self.early_compatible
    }

    async fn pre_tool_call(
        &self,
        _info: &mut ToolCallInfo<'_>,
    ) -> InterceptorResult<PreToolAction> {
        if self.phase == InterceptorPhase::PreToolCall {
            self.wait().await;
        }
        Ok(PreToolAction::Continue)
    }

    async fn on_assistant_turn_end(
        &self,
        _context: AssistantTurnEndContext<'_>,
    ) -> InterceptorResult<TurnEndAction> {
        if self.phase == InterceptorPhase::AssistantTurnEnd {
            self.wait().await;
        }
        Ok(TurnEndAction::Finish)
    }
}

fn send_policy_response(tx: &tokio::sync::mpsc::UnboundedSender<Result<Event, ClientError>>) {
    for event in [
        Event::tool_use_start(0, "policy_call", "policy_tool"),
        Event::tool_input_delta(0, "{}"),
        Event::tool_use_stop(0),
        Event::usage(10, 3),
        Event::Status(StatusEvent {
            status: ResponseStatus::Completed,
        }),
    ] {
        tx.send(Ok(event)).unwrap();
    }
}

fn assert_policy_interruption(exit: &EngineRunExit, pause: bool) {
    if pause {
        assert!(matches!(exit, EngineRunExit::Paused), "{exit:?}");
    } else {
        assert!(
            matches!(
                exit,
                EngineRunExit::Interrupted(RunInterruptionReason::Cancelled)
            ),
            "{exit:?}"
        );
    }
}

fn call_and_result_count(history: &History) -> (usize, usize) {
    (
        history
            .items()
            .filter(
                |item| matches!(item, Item::ToolCall { call_id, .. } if call_id == "policy_call"),
            )
            .count(),
        history
            .items()
            .filter(
                |item| matches!(item, Item::ToolResult { call_id, .. } if call_id == "policy_call"),
            )
            .count(),
    )
}

#[tokio::test]
async fn response_complete_pending_policies_interrupt_before_release_and_preserve_not_started() {
    for route in [
        PolicyRoute::AfterResponse,
        PolicyRoute::ProviderFallback,
        PolicyRoute::InterceptorFallback,
    ] {
        for phase in [
            InterceptorPhase::PreToolCall,
            InterceptorPhase::AssistantTurnEnd,
        ] {
            for pause in [false, true] {
                let (client, tx) = ControlledStreamClient::new(route.completion_support());
                let mut engine = Engine::new(client);
                route.configure(&mut engine);
                let policy = PolicyBarrier::new(phase, route);
                let probe = policy.clone();
                engine.set_interceptor(policy);
                let tool = SlowTool::new("policy_tool", 0);
                engine.register_tool(tool.definition());
                let usage = Arc::new(AtomicUsize::new(0));
                let usage_probe = usage.clone();
                engine.on_usage(move |_| {
                    usage_probe.fetch_add(1, Ordering::SeqCst);
                });
                let signal = if pause {
                    engine.pause_sender()
                } else {
                    engine.cancel_sender()
                };
                let run = tokio::spawn(async move {
                    let mut history = History::new();
                    let output = engine.run(&mut history, "run").await;
                    (output, history)
                });
                send_policy_response(&tx);
                drop(tx);
                tokio::time::timeout(Duration::from_secs(2), probe.entered.notified())
                    .await
                    .expect("policy entered");
                signal.send(()).await.unwrap();
                let (output, history) = tokio::time::timeout(Duration::from_secs(2), run).await
                    .unwrap_or_else(|_| panic!("{route:?}/{phase:?}/pause={pause}: interruption waited for policy release"))
                    .unwrap();
                assert_policy_interruption(&output.result, pause);
                assert_eq!(tool.call_count(), 0);
                assert_eq!(call_and_result_count(&history), (1, 0));
                assert!(history.items().any(|item| matches!(
                    item,
                    Item::ToolCall {
                        execution_id: None,
                        status: None | Some(agen::llm_client::ItemStatus::Completed),
                        ..
                    }
                )));
                assert_eq!(usage.load(Ordering::SeqCst), 1);
                assert_eq!(probe.invocations.load(Ordering::SeqCst), 1);
                probe.release.notify_one(); // late permission cannot create a task
                assert_eq!(probe.continues.load(Ordering::SeqCst), 0);
                assert_eq!(tool.call_count(), 0);

                // Recreate both history and engine as a restore boundary. Only
                // proven NotStarted is allowed to run, with normal pre-tool policy.
                let mut restored_history: History =
                    serde_json::from_str(&serde_json::to_string(&history).unwrap()).unwrap();
                let mut restored =
                    Engine::new(MockLlmClient::new(vec![Event::Status(StatusEvent {
                        status: ResponseStatus::Completed,
                    })]));
                restored.set_max_turns(Some(1));
                restored.register_tool(tool.definition());
                let _ = restored.resume(&mut restored_history).await;
                assert_eq!(tool.call_count(), 1);
                assert_eq!(call_and_result_count(&restored_history), (1, 1));
                assert_eq!(usage.load(Ordering::SeqCst), 1);
            }
        }
    }
}

#[tokio::test]
async fn policy_final_poll_signal_prevents_provider_ownership_even_with_continue() {
    for route in [
        PolicyRoute::AfterResponse,
        PolicyRoute::ProviderFallback,
        PolicyRoute::InterceptorFallback,
        PolicyRoute::Early,
    ] {
        for pause in [false, true] {
            let (client, tx) = ControlledStreamClient::new(route.completion_support());
            let mut engine = Engine::new(client);
            route.configure(&mut engine);
            let mut policy = PolicyBarrier::new(InterceptorPhase::PreToolCall, route);
            policy.signal_on_continue = Some(if pause {
                engine.pause_sender()
            } else {
                engine.cancel_sender()
            });
            let probe = policy.clone();
            engine.set_interceptor(policy);
            let tool = SlowTool::new("policy_tool", 0);
            engine.register_tool(tool.definition());
            let run = tokio::spawn(async move {
                let mut history = History::new();
                let output = engine.run(&mut history, "run").await;
                (output, history)
            });
            send_policy_response(&tx);
            drop(tx);
            tokio::time::timeout(Duration::from_secs(2), probe.entered.notified())
                .await
                .expect("policy entered");
            probe.release.notify_one();
            let (output, history) = tokio::time::timeout(Duration::from_secs(2), run)
                .await
                .expect("final-poll signal processed")
                .unwrap();
            assert_policy_interruption(&output.result, pause);
            assert_eq!(probe.continues.load(Ordering::SeqCst), 1);
            assert_eq!(probe.invocations.load(Ordering::SeqCst), 1);
            assert_eq!(
                tool.call_count(),
                0,
                "{route:?}/pause={pause}: Continue bypassed queued interruption"
            );
            assert_eq!(call_and_result_count(&history), (1, 0));
        }
    }
}

// Provider owns the terminal channel. Cancel acknowledges receipt but does not
// manufacture a result, so tests can release a real terminal output or deliver
// it after the engine's confirmation deadline (without a live side effect).
#[derive(Clone)]
struct PolicyOwnedTool {
    starts: Arc<AtomicUsize>,
    started: Arc<tokio::sync::Notify>,
    cancel_requested: Arc<tokio::sync::Notify>,
    terminal: Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<ToolOutput>>>>,
    retired: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl Tool for PolicyOwnedTool {
    async fn execute(&self, _: &str, _: ToolExecutionContext) -> Result<ToolOutput, ToolError> {
        let _retired = NotifyOnDrop(self.retired.clone());
        self.starts.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        Ok(self.terminal.lock().await.take().unwrap().await.unwrap())
    }
    async fn cancel(&self, _: &str) -> Result<(), ToolError> {
        self.cancel_requested.notify_one();
        Ok(())
    }
}

#[tokio::test]
async fn pending_turn_end_interrupts_drain_owned_early_attempt_and_fence_late_result_on_restore() {
    for pause in [false, true] {
        for late in [false, true] {
            let (client, tx) = ControlledStreamClient::new(ToolCallCompletionSupport::PerBlock);
            let mut engine = Engine::new(client);
            PolicyRoute::Early.configure(&mut engine);
            engine.set_tool_execution_policy(ToolExecutionPolicy {
                pause_safe_boundary_timeout: Duration::ZERO,
                cancellation_request_timeout: Duration::from_secs(1),
                terminal_confirmation_timeout: if late {
                    Duration::ZERO
                } else {
                    Duration::from_secs(2)
                },
            });
            let policy = PolicyBarrier::new(InterceptorPhase::AssistantTurnEnd, PolicyRoute::Early);
            let probe = policy.clone();
            engine.set_interceptor(policy);
            let (terminal_tx, terminal_rx) = tokio::sync::oneshot::channel();
            let tool = PolicyOwnedTool {
                starts: Arc::new(AtomicUsize::new(0)),
                started: Arc::new(tokio::sync::Notify::new()),
                cancel_requested: Arc::new(tokio::sync::Notify::new()),
                terminal: Arc::new(tokio::sync::Mutex::new(Some(terminal_rx))),
                retired: Arc::new(tokio::sync::Notify::new()),
            };
            let definition: ToolDefinition = {
                let tool = tool.clone();
                Arc::new(move || {
                    (
                        ToolMeta::new("policy_tool")
                            .input_schema(serde_json::json!({"type":"object"})),
                        Arc::new(tool.clone()) as Arc<dyn Tool>,
                    )
                })
            };
            engine.register_tool(definition.clone());
            let committed = Arc::new(AtomicUsize::new(0));
            let commit_probe = committed.clone();
            engine.on_history_append(move |item| {
                if matches!(item, Item::ToolResult { .. }) {
                    commit_probe.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            });
            let published = Arc::new(AtomicUsize::new(0));
            let publish_probe = published.clone();
            let commit_probe = committed.clone();
            engine.on_tool_result(move |_| {
                assert_eq!(
                    commit_probe.load(Ordering::SeqCst),
                    1,
                    "commit before publication"
                );
                publish_probe.fetch_add(1, Ordering::SeqCst);
            });
            let usage = Arc::new(AtomicUsize::new(0));
            let usage_probe = usage.clone();
            engine.on_usage(move |_| {
                usage_probe.fetch_add(1, Ordering::SeqCst);
            });
            let signal = if pause {
                engine.pause_sender()
            } else {
                engine.cancel_sender()
            };
            let run = tokio::spawn(async move {
                let mut history = History::new();
                let output = engine.run(&mut history, "run").await;
                (output, history)
            });
            // Wait for ownership before completing the assistant response.
            for event in [
                Event::tool_use_start(0, "policy_call", "policy_tool"),
                Event::tool_input_delta(0, "{}"),
                Event::tool_use_stop(0),
            ] {
                tx.send(Ok(event)).unwrap();
            }
            tokio::time::timeout(Duration::from_secs(2), tool.started.notified())
                .await
                .expect("early provider started");
            tx.send(Ok(Event::usage(10, 3))).unwrap();
            tx.send(Ok(Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            })))
            .unwrap();
            drop(tx);
            tokio::time::timeout(Duration::from_secs(2), probe.entered.notified())
                .await
                .expect("turn-end policy pending");
            signal.send(()).await.unwrap();
            tokio::time::timeout(Duration::from_secs(2), tool.cancel_requested.notified())
                .await
                .expect("owned provider cancellation progresses before policy release");
            let terminal_tx = if late {
                Some(terminal_tx)
            } else {
                terminal_tx
                    .send(ToolOutput::from("confirmed after interruption".to_string()))
                    .unwrap();
                None
            };
            let (output, history) = tokio::time::timeout(Duration::from_secs(2), run)
                .await
                .expect("terminalization does not await turn-end policy")
                .unwrap();
            assert_policy_interruption(&output.result, pause);
            assert_eq!(call_and_result_count(&history), (1, 1));
            assert_eq!(committed.load(Ordering::SeqCst), 1);
            assert_eq!(published.load(Ordering::SeqCst), 1);
            assert_eq!(usage.load(Ordering::SeqCst), 1);
            assert!(history.items().any(|item| matches!(
                item,
                Item::ToolCall {
                    execution_id: Some(_),
                    status: Some(agen::llm_client::ItemStatus::InProgress),
                    ..
                }
            )));
            assert!(history.items().any(|item| matches!(item, Item::ToolResult { disposition, .. } if *disposition == if late { ToolResultDisposition::OutcomeUnknown } else { ToolResultDisposition::Success })));
            if let Some(terminal_tx) = terminal_tx {
                tokio::time::timeout(Duration::from_secs(2), tool.retired.notified())
                    .await
                    .expect("forced-close retired the owned receiver");
                // Force-close retires the receiver; a provider's late completion
                // cannot reenter history or replace OutcomeUnknown.
                assert!(
                    terminal_tx
                        .send(ToolOutput::from("late completion".to_string()))
                        .is_err()
                );
            }
            probe.release.notify_one();
            assert_eq!(probe.continues.load(Ordering::SeqCst), 0);
            let original_items = history.items().cloned().collect::<Vec<_>>();
            let mut resumed_history = history.clone();
            let mut resumed_engine = output.engine;
            let _ = resumed_engine.resume(&mut resumed_history).await;
            assert_eq!(
                tool.starts.load(Ordering::SeqCst),
                1,
                "same-engine resume cannot rerun a terminal attempt"
            );
            assert_eq!(call_and_result_count(&resumed_history), (1, 1));
            let mut restored_history: History =
                serde_json::from_str(&serde_json::to_string(&history).unwrap()).unwrap();
            let restored_client = MockLlmClient::new(vec![Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            })]);
            let request_probe = restored_client.clone();
            let mut restored = Engine::new(restored_client);
            restored.register_tool(definition);
            restored.set_max_turns(Some(1));
            let _ = restored.resume(&mut restored_history).await;
            let requests = request_probe.requests();
            assert_eq!(requests.len(), 1);
            let replay = requests[0]
                .items
                .iter()
                .filter_map(|item| match item {
                    Item::ToolCall { call_id, .. } => Some(format!("call:{call_id}")),
                    Item::ToolResult { call_id, .. } => Some(format!("result:{call_id}")),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(replay, ["call:policy_call", "result:policy_call"]);
            assert_eq!(tool.starts.load(Ordering::SeqCst), 1);
            assert_eq!(call_and_result_count(&restored_history), (1, 1));
            assert_eq!(
                restored_history
                    .items()
                    .take(original_items.len())
                    .cloned()
                    .collect::<Vec<_>>(),
                original_items,
                "restore must not rewrite original history"
            );
            assert_eq!(published.load(Ordering::SeqCst), 1);
        }
    }
}

#[tokio::test]
async fn pending_turn_end_pause_preserves_natural_safe_boundary_without_cancelling_started_tool() {
    let (client, tx) = ControlledStreamClient::new(ToolCallCompletionSupport::PerBlock);
    let mut engine = Engine::new(client);
    PolicyRoute::Early.configure(&mut engine);
    engine.set_tool_execution_policy(ToolExecutionPolicy {
        pause_safe_boundary_timeout: Duration::from_secs(2),
        ..ToolExecutionPolicy::default()
    });
    let policy = PolicyBarrier::new(InterceptorPhase::AssistantTurnEnd, PolicyRoute::Early);
    let probe = policy.clone();
    engine.set_interceptor(policy);
    let tool = SafePauseTool::new();
    // Use this tool's actual public name in the stream fixture.
    engine.register_tool(tool.definition());
    let pause = engine.pause_sender();
    let run = tokio::spawn(async move {
        let mut history = History::new();
        let output = engine.run(&mut history, "run").await;
        (output, history)
    });
    for event in [
        Event::tool_use_start(0, "policy_call", "safe_pause"),
        Event::tool_input_delta(0, "{}"),
        Event::tool_use_stop(0),
        Event::Status(StatusEvent {
            status: ResponseStatus::Completed,
        }),
    ] {
        tx.send(Ok(event)).unwrap();
    }
    drop(tx);
    tokio::time::timeout(Duration::from_secs(2), probe.entered.notified())
        .await
        .expect("turn-end entered");
    pause.send(()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), probe.retired.notified())
        .await
        .expect("pending policy interrupted before tool release");
    tool.release.notify_one();
    let (output, history) = tokio::time::timeout(Duration::from_secs(2), run)
        .await
        .expect("safe boundary collected")
        .unwrap();
    assert_policy_interruption(&output.result, true);
    assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
    assert_eq!(tool.cancellations.load(Ordering::SeqCst), 0);
    assert_eq!(call_and_result_count(&history), (1, 1));
    probe.release.notify_one();
    assert_eq!(probe.continues.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn turn_end_final_poll_signal_wins_over_finish_without_tools() {
    for pause in [false, true] {
        let (client, tx) = ControlledStreamClient::new(ToolCallCompletionSupport::PerBlock);
        let mut engine = Engine::new(client);
        let mut policy = PolicyBarrier::new(InterceptorPhase::AssistantTurnEnd, PolicyRoute::Early);
        policy.signal_on_continue = Some(if pause {
            engine.pause_sender()
        } else {
            engine.cancel_sender()
        });
        let probe = policy.clone();
        engine.set_interceptor(policy);
        let run = tokio::spawn(async move {
            let mut history = History::new();
            engine.run(&mut history, "run").await
        });
        tx.send(Ok(Event::Status(StatusEvent {
            status: ResponseStatus::Completed,
        })))
        .unwrap();
        drop(tx);
        tokio::time::timeout(Duration::from_secs(2), probe.entered.notified())
            .await
            .expect("turn-end entered");
        probe.release.notify_one();
        let output = tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .expect("final-poll signal processed")
            .unwrap();
        assert_policy_interruption(&output.result, pause);
        assert_eq!(probe.continues.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn turn_end_pause_deadline_reclaims_started_sibling_while_post_policy_is_pending() {
    struct TurnAndPostBarrier {
        turn: PolicyBarrier,
        post: PolicyBarrier,
    }
    #[async_trait]
    impl Interceptor for TurnAndPostBarrier {
        fn supports_early_tool_dispatch(&self) -> bool {
            true
        }
        async fn on_assistant_turn_end(
            &self,
            _: AssistantTurnEndContext<'_>,
        ) -> InterceptorResult<TurnEndAction> {
            self.turn.wait().await;
            Ok(TurnEndAction::Finish)
        }
        async fn post_tool_call(
            &self,
            _: &ToolResultInfo<'_>,
        ) -> InterceptorResult<PostToolAction> {
            self.post.wait().await;
            Ok(PostToolAction::Continue)
        }
    }

    let (client, tx) = ControlledStreamClient::new(ToolCallCompletionSupport::PerBlock);
    let mut engine = Engine::new(client);
    engine.set_tool_execution_policy(ToolExecutionPolicy {
        pause_safe_boundary_timeout: Duration::from_millis(500),
        cancellation_request_timeout: Duration::from_secs(1),
        terminal_confirmation_timeout: Duration::from_secs(2),
    });
    let turn = PolicyBarrier::new(InterceptorPhase::AssistantTurnEnd, PolicyRoute::Early);
    let post = PolicyBarrier::new(InterceptorPhase::PostToolCall, PolicyRoute::Early);
    engine.set_interceptor(TurnAndPostBarrier {
        turn: turn.clone(),
        post: post.clone(),
    });
    let completed = BarrierTool::new("completed_before_pause");
    engine.register_tool(completed.definition());
    let (terminal_tx, terminal_rx) = tokio::sync::oneshot::channel();
    let sibling = PolicyOwnedTool {
        starts: Arc::new(AtomicUsize::new(0)),
        started: Arc::new(tokio::sync::Notify::new()),
        cancel_requested: Arc::new(tokio::sync::Notify::new()),
        terminal: Arc::new(tokio::sync::Mutex::new(Some(terminal_rx))),
        retired: Arc::new(tokio::sync::Notify::new()),
    };
    let definition: ToolDefinition = {
        let sibling = sibling.clone();
        Arc::new(move || {
            (
                ToolMeta::new("pending_sibling").input_schema(serde_json::json!({"type":"object"})),
                Arc::new(sibling.clone()) as Arc<dyn Tool>,
            )
        })
    };
    engine.register_tool(definition.clone());
    let committed = Arc::new(AtomicUsize::new(0));
    let commit_probe = committed.clone();
    engine.on_history_append(move |item| {
        if matches!(item, Item::ToolResult { .. }) {
            commit_probe.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    });
    let published = Arc::new(AtomicUsize::new(0));
    let publish_probe = published.clone();
    let commit_probe = committed.clone();
    engine.on_tool_result(move |_| {
        let n = publish_probe.fetch_add(1, Ordering::SeqCst) + 1;
        assert_eq!(commit_probe.load(Ordering::SeqCst), n);
    });
    let pause = engine.pause_sender();
    let run = tokio::spawn(async move {
        let mut history = History::new();
        let output = engine.run(&mut history, "run").await;
        (output, history)
    });
    for (index, id, name) in [
        (0, "policy_call", "completed_before_pause"),
        (1, "sibling_call", "pending_sibling"),
    ] {
        for event in [
            Event::tool_use_start(index, id, name),
            Event::tool_input_delta(index, "{}"),
            Event::tool_use_stop(index),
        ] {
            tx.send(Ok(event)).unwrap();
        }
    }
    tokio::time::timeout(Duration::from_secs(2), completed.started.notified())
        .await
        .expect("first provider owned");
    tokio::time::timeout(Duration::from_secs(2), sibling.started.notified())
        .await
        .expect("sibling provider owned");
    tx.send(Ok(Event::Status(StatusEvent {
        status: ResponseStatus::Completed,
    })))
    .unwrap();
    drop(tx);
    tokio::time::timeout(Duration::from_secs(2), turn.entered.notified())
        .await
        .expect("turn-end pending");
    pause.send(()).await.unwrap(); // only one interruption signal
    tokio::time::timeout(Duration::from_secs(2), turn.retired.notified())
        .await
        .expect("turn-end interrupted");
    completed.release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), post.entered.notified())
        .await
        .expect("completed result's post policy pending");
    assert_eq!(committed.load(Ordering::SeqCst), 1);
    assert_eq!(published.load(Ordering::SeqCst), 1);
    tokio::time::timeout(Duration::from_secs(2), sibling.cancel_requested.notified()).await.expect("original Pause deadline must reach sibling cancellation without releasing either policy");
    terminal_tx
        .send(ToolOutput::from("confirmed sibling terminal".to_string()))
        .unwrap();
    let (output, history) = tokio::time::timeout(Duration::from_secs(2), run)
        .await
        .expect("all owned tools reclaimed")
        .unwrap();
    assert_policy_interruption(&output.result, true);
    assert_eq!(committed.load(Ordering::SeqCst), 2);
    assert_eq!(published.load(Ordering::SeqCst), 2);
    assert_eq!(
        history
            .items()
            .filter(|item| matches!(item, Item::ToolResult { .. }))
            .count(),
        2
    );
    assert_eq!(completed.starts.load(Ordering::SeqCst), 1);
    assert_eq!(sibling.starts.load(Ordering::SeqCst), 1);
    assert_eq!(post.invocations.load(Ordering::SeqCst), 1);
    assert_eq!(post.continues.load(Ordering::SeqCst), 0);
    turn.release.notify_one();
    post.release.notify_one();
    let mut restored_history: History =
        serde_json::from_str(&serde_json::to_string(&history).unwrap()).unwrap();
    let mut restored = Engine::new(MockLlmClient::new(vec![Event::Status(StatusEvent {
        status: ResponseStatus::Completed,
    })]));
    restored.register_tool(completed.definition());
    restored.register_tool(definition);
    restored.set_max_turns(Some(1));
    let _ = restored.resume(&mut restored_history).await;
    assert_eq!(completed.starts.load(Ordering::SeqCst), 1);
    assert_eq!(sibling.starts.load(Ordering::SeqCst), 1);
    assert_eq!(
        restored_history
            .items()
            .filter(|item| matches!(item, Item::ToolResult { .. }))
            .count(),
        2
    );
}

mod execution_failures {
    use super::*;
    use agen::tool::ToolOutputLimits;

    const CALL: &str = "failure_call";
    const NAME: &str = "control_failure";
    const EXPLANATION: &str =
        "Worker input could not be observed because the Runtime connection closed.";

    fn call_and_result_count(history: &History) -> (usize, usize) {
        let calls = history
            .items()
            .filter(|item| {
                matches!(item,
            Item::ToolCall { call_id, .. } if call_id == CALL)
            })
            .count();
        let results = history
            .items()
            .filter(|item| {
                matches!(item,
            Item::ToolResult { call_id, .. } if call_id == CALL)
            })
            .count();
        (calls, results)
    }

    #[derive(Clone)]
    struct FailureTool {
        output: ToolOutput,
        calls: Arc<AtomicUsize>,
    }

    impl FailureTool {
        fn new(boundary: &str, state: &str, explanation: &str) -> Self {
            // Agen deliberately does not depend on a domain or the tools adapter.
            // This provider fixture exercises lossless propagation, not projection.
            let content = serde_json::json!({
                "boundary": boundary,
                "failure": {
                    "code": "runtime_control",
                    "explanation": explanation,
                    "details": {"operation": "input", "cause": "transport"}
                },
                "result": {"request_id": "request-1", "state": state}
            })
            .to_string();
            Self {
                output: ToolOutput {
                    summary: explanation.to_owned(),
                    content: Some(content),
                    attachments: Vec::new(),
                },
                calls: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn definition(&self) -> ToolDefinition {
            let tool = self.clone();
            Arc::new(move || {
                (
                    ToolMeta::new(NAME).input_schema(serde_json::json!({"type": "object"})),
                    Arc::new(tool.clone()) as Arc<dyn Tool>,
                )
            })
        }
    }

    #[async_trait]
    impl Tool for FailureTool {
        async fn execute(&self, _: &str, _: ToolExecutionContext) -> Result<ToolOutput, ToolError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(ToolError::ExecutionFailure(self.output.clone()))
        }
    }

    fn completed() -> Vec<Event> {
        vec![
            Event::text_delta(0, "done"),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ]
    }

    fn call_response(name: &str, arguments: &str) -> Vec<Event> {
        vec![
            Event::tool_use_start(0, CALL, name),
            Event::tool_input_delta(0, arguments),
            Event::tool_use_stop(0),
            Event::Status(StatusEvent {
                status: ResponseStatus::Completed,
            }),
        ]
    }

    fn client(name: &str, arguments: &str) -> MockLlmClient {
        MockLlmClient::with_responses(vec![call_response(name, arguments), completed()])
            .with_completion_support(ToolCallCompletionSupport::PerBlock)
    }

    fn result_item<'a>(items: impl IntoIterator<Item = &'a Item>) -> &'a Item {
        let mut results = items
            .into_iter()
            .filter(|item| matches!(item, Item::ToolResult { call_id, .. } if call_id == CALL));
        let item = results
            .next()
            .expect("terminal result for the registered call");
        assert!(results.next().is_none(), "exactly one terminal result");
        item
    }

    fn assert_failure(item: &Item, tool: &FailureTool, details_present: bool) {
        let Item::ToolResult {
            summary,
            content,
            disposition,
            is_error,
            attachments,
            ..
        } = item
        else {
            panic!("expected tool result");
        };
        assert_eq!(*disposition, ToolResultDisposition::Error);
        assert!(
            *is_error,
            "decoding a failure report is not execution success"
        );
        assert!(summary.starts_with(&tool.output.summary));
        assert!(attachments.is_empty());
        if details_present {
            assert_eq!(summary, &tool.output.summary);
            assert_eq!(content, &tool.output.content);
            let report: serde_json::Value =
                serde_json::from_str(content.as_ref().unwrap()).unwrap();
            assert_eq!(report["failure"]["explanation"], tool.output.summary);
            assert_eq!(report["failure"]["details"]["cause"], "transport");
            assert_eq!(report["failure"]["details"]["operation"], "input");
            assert_eq!(report["result"]["request_id"], "request-1");
        } else {
            assert!(
                content.is_none(),
                "oversized error details must be absent, never partial JSON"
            );
        }
    }

    #[tokio::test]
    async fn registered_failure_survives_history_next_request_and_restart_without_reexecution() {
        for mode in [
            ToolCallDispatchMode::AfterResponse,
            ToolCallDispatchMode::OnToolCallComplete,
        ] {
            let tool = FailureTool::new("execution", "rejected", EXPLANATION);
            let client = client(NAME, "{}");
            let probe = client.clone();
            let mut engine = Engine::new(client);
            engine.set_tool_call_dispatch_mode(mode);
            engine.register_tool(tool.definition());
            let committed = Arc::new(Mutex::new(Vec::new()));
            let commit_probe = committed.clone();
            engine.on_history_append(move |item| {
                if matches!(item, Item::ToolResult { .. }) {
                    commit_probe.lock().unwrap().push(item.clone());
                }
                Ok(())
            });
            let published = Arc::new(AtomicUsize::new(0));
            let publish_probe = published.clone();
            let commit_probe = committed.clone();
            let expected = tool.output.clone();
            engine.on_tool_result(move |result| {
                assert_eq!(
                    commit_probe.lock().unwrap().len(),
                    1,
                    "commit before publication"
                );
                assert_eq!(result.summary, expected.summary);
                assert_eq!(result.content, expected.content);
                assert_eq!(result.disposition, ToolResultDisposition::Error);
                assert!(result.is_error);
                publish_probe.fetch_add(1, Ordering::SeqCst);
            });
            let mut history = History::new();
            let output = engine.run(&mut history, "send input").await;
            assert!(matches!(output.result, EngineRunExit::Finished));
            assert_eq!(call_and_result_count(&history), (1, 1));
            assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
            assert_eq!(published.load(Ordering::SeqCst), 1);
            let durable = result_item(history.items());
            assert_failure(durable, &tool, true);
            assert_eq!(&committed.lock().unwrap()[0], durable);
            let requests = probe.requests();
            assert_eq!(requests.len(), 2);
            assert_eq!(result_item(&requests[1].items), durable);
            // This is Engine history reconstruction, not a claim of DB persistence.
            let mut restored_history: History =
                serde_json::from_str(&serde_json::to_string(&history).unwrap()).unwrap();
            let restored_client = MockLlmClient::new(completed());
            let restored_probe = restored_client.clone();
            let mut restored = Engine::new(restored_client);
            restored.set_tool_call_dispatch_mode(mode);
            restored.register_tool(tool.definition());
            let output = restored.resume(&mut restored_history).await;
            assert!(matches!(output.result, EngineRunExit::Finished));
            let requests = restored_probe.requests();
            assert_eq!(requests.len(), 1);
            assert_eq!(result_item(&requests[0].items), durable);
            assert_eq!(call_and_result_count(&restored_history), (1, 1));
            assert_eq!(
                tool.calls.load(Ordering::SeqCst),
                1,
                "terminal failure is not pending work"
            );
        }
    }

    #[tokio::test]
    async fn failure_content_limit_is_atomic_and_counts_encoded_utf8_bytes() {
        let explanation = "Runtime closed: \"入力\"\n\\connection\u{0001}";
        let tool = FailureTool::new("execution", "rejected", explanation);
        let content = tool.output.content.as_ref().unwrap();
        let bytes = content.len();
        assert!(
            bytes > content.chars().count(),
            "fixture distinguishes bytes from characters"
        );
        assert!(content.contains("\\n") && content.contains("\\u0001"));
        for mode in [
            ToolCallDispatchMode::AfterResponse,
            ToolCallDispatchMode::OnToolCallComplete,
        ] {
            for limit in [0, 1, content.chars().count(), bytes - 1, bytes, bytes + 1] {
                let client = client(NAME, "{}");
                let probe = client.clone();
                let mut engine = Engine::new(client);
                engine.set_tool_call_dispatch_mode(mode);
                engine.set_tool_output_limits(Some(ToolOutputLimits {
                    default_max_bytes: limit,
                    per_tool: Default::default(),
                }));
                engine.register_tool(tool.definition());
                let mut history = History::new();
                let output = engine.run(&mut history, "send input").await;
                assert!(matches!(output.result, EngineRunExit::Finished));
                assert_eq!(call_and_result_count(&history), (1, 1));
                let durable = result_item(history.items());
                assert_failure(durable, &tool, limit >= bytes);
                let requests = probe.requests();
                assert_eq!(requests.len(), 2);
                assert_eq!(result_item(&requests[1].items), durable);
            }
        }
    }

    #[tokio::test]
    async fn observation_failure_preserves_unknown_and_dispatched_domain_states_without_retry() {
        for mode in [
            ToolCallDispatchMode::AfterResponse,
            ToolCallDispatchMode::OnToolCallComplete,
        ] {
            for state in ["unknown", "dispatched"] {
                for explanation in [
                    EXPLANATION,
                    "Input observation is unavailable; acceptance is unconfirmed.",
                ] {
                    let tool = FailureTool::new("observation", state, explanation);
                    let client = client(NAME, "{}");
                    let probe = client.clone();
                    let mut engine = Engine::new(client);
                    engine.set_tool_call_dispatch_mode(mode);
                    engine.register_tool(tool.definition());
                    let mut history = History::new();
                    let output = engine.run(&mut history, "send input").await;
                    assert!(matches!(output.result, EngineRunExit::Finished));
                    let durable = result_item(history.items());
                    assert_failure(durable, &tool, true);
                    let Item::ToolResult {
                        content: Some(content),
                        ..
                    } = durable
                    else {
                        unreachable!()
                    };
                    let report: serde_json::Value = serde_json::from_str(content).unwrap();
                    assert_eq!(report["boundary"], "observation");
                    assert_eq!(report["result"]["state"], state);
                    assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
                    let requests = probe.requests();
                    assert_eq!(requests.len(), 2);
                    assert_eq!(result_item(&requests[1].items), durable);
                }
            }
        }
    }

    #[tokio::test]
    async fn dispatch_and_argument_errors_do_not_execute_or_manufacture_domain_failure_details() {
        for mode in [
            ToolCallDispatchMode::AfterResponse,
            ToolCallDispatchMode::OnToolCallComplete,
        ] {
            for (name, arguments) in [("not_registered", "{}"), (NAME, "{invalid")] {
                let tool = FailureTool::new("execution", "rejected", EXPLANATION);
                let client = client(name, arguments);
                let probe = client.clone();
                let mut engine = Engine::new(client);
                engine.set_tool_call_dispatch_mode(mode);
                engine.register_tool(tool.definition());
                let mut history = History::new();
                let output = engine.run(&mut history, "send input").await;
                assert!(matches!(output.result, EngineRunExit::Finished));
                assert_eq!(tool.calls.load(Ordering::SeqCst), 0);
                assert_eq!(call_and_result_count(&history), (1, 1));
                let durable = result_item(history.items());
                let Item::ToolResult {
                    disposition,
                    is_error,
                    summary,
                    content,
                    ..
                } = durable
                else {
                    unreachable!()
                };
                assert_eq!(*disposition, ToolResultDisposition::Error);
                assert!(*is_error);
                assert!(!summary.contains(EXPLANATION));
                assert!(
                    content.is_none(),
                    "dispatch failure has no fabricated domain result"
                );
                let requests = probe.requests();
                assert_eq!(requests.len(), 2);
                assert_eq!(result_item(&requests[1].items), durable);
            }
        }
    }

    #[tokio::test]
    async fn failure_result_commit_rejection_prevents_callback_and_next_model_publication() {
        for mode in [
            ToolCallDispatchMode::AfterResponse,
            ToolCallDispatchMode::OnToolCallComplete,
        ] {
            let tool = FailureTool::new("execution", "rejected", EXPLANATION);
            let client = client(NAME, "{}");
            let probe = client.clone();
            let mut engine = Engine::new(client);
            engine.set_tool_call_dispatch_mode(mode);
            engine.register_tool(tool.definition());
            let attempts = Arc::new(AtomicUsize::new(0));
            let attempt_probe = attempts.clone();
            engine.on_history_append(move |item| {
                if matches!(item, Item::ToolResult { .. }) {
                    attempt_probe.fetch_add(1, Ordering::SeqCst);
                    return Err("injected failure-result storage rejection".to_owned());
                }
                Ok(())
            });
            let published = Arc::new(AtomicUsize::new(0));
            let publish_probe = published.clone();
            engine.on_tool_result(move |_| {
                publish_probe.fetch_add(1, Ordering::SeqCst);
            });
            let mut history = History::new();
            let output = engine.run(&mut history, "send input").await;
            assert!(matches!(
                output.result,
                EngineRunExit::Interrupted(RunInterruptionReason::Unexpected(
                    EngineError::HistoryAppend(_)
                ))
            ));
            assert_eq!(
                tool.calls.load(Ordering::SeqCst),
                1,
                "storage failure must not replay the effect"
            );
            assert!(
                attempts.load(Ordering::SeqCst) >= 1,
                "fault reached the result commit boundary"
            );
            assert_eq!(call_and_result_count(&history), (1, 0));
            assert_eq!(published.load(Ordering::SeqCst), 0);
            assert_eq!(
                probe.requests().len(),
                1,
                "uncommitted result cannot reach another model request"
            );
        }
    }
}
