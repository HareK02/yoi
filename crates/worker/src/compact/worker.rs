//! Summarization and reference-file selection by the compaction Internal Worker.
//!
//! Ordinary history uses a bounded overview plus exploration, while the previous Host-produced
//! `CompactionSummary` is mandatory full-text input independent of overview and retention budgets.
//! The replacement supersedes that old summary; it is excluded from both ordinary overview and
//! retained tail. Other derived context remains subject to normal retention. Current tasks and
//! recent progress support continuity, but do not replace original goals or completion conditions.
//!
//! The full inherited summary still counts against the hard compactor input cap. Before provider
//! measurements exist, occupancy includes input, system prompt, and installed tools. The normal
//! Feature installs typed request/tool hooks to enforce this cap, including persisted budget warnings; overflow fails
//! without activating a replacement rather than clipping mandatory material. Provider failures
//! likewise leave the source active. Estimates are not exact model-token guarantees.
//!
//! Results collect in [`CompactWorkerContext`]; [`crate::Worker::compact`] validates, saves,
//! and activates them. Missing summaries and hard input/output limits fail compaction. An oversized
//! output gets a bounded rewrite attempt. The assembled replacement's result-context threshold is
//! advisory: a warning neither drops content nor bypasses subsequent request-time safety checks.
//! Deterministic transport/retention tests do not prove a model's semantic retention of user intent.
//!
//! Auto-read accepts only UTF-8 text through the current WorkdirSession, checking scope and
//! the aggregate budget. Images, binary data, and truncated content stay out of the body;
//! paths can remain as references for the next request. Naming a reference grants no read
//! authority; incorporating it into the compacted result still follows actual read conditions.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use agen::tool::{Tool, ToolDefinition, ToolError, ToolMeta, ToolOutput};
use async_trait::async_trait;
use serde::Deserialize;
#[cfg(test)]
use workdir::LocalWorkdirSession;
use workdir::{ReadRequest, WorkdirPath, WorkdirSessionHandle};

use crate::feature::{
    FeatureDescriptor, FeatureHookPoint, FeatureInstallContext, FeatureInstallError, FeatureModule,
    HookDeclaration, ToolContribution, ToolDeclaration,
};
use crate::fs_view::ReadRequirement;
use crate::hook::{
    Hook, HookError, HookErrorCategory, HookExecutionPolicy, HookPreToolAction,
    HookRequestReadyAction, PreToolCall, RequestInputBudget, RequestReady, RequestReadyContext,
    ToolCallSummary,
};

/// Aggregated output of a compact worker run.
#[derive(Debug, Default, Clone)]
pub(crate) struct CompactWorkerContext {
    pub read_required: Vec<ReadRequirement>,
    pub references: Vec<PathBuf>,
    pub summary: Option<String>,
    /// Tokens already consumed by `mark_read_required` calls.
    pub auto_read_consumed: u64,
    /// Aggregate cap. `0` treats the budget as disabled.
    pub auto_read_budget: u64,
}

impl CompactWorkerContext {
    pub(crate) fn with_budget(auto_read_budget: u64) -> Self {
        Self {
            auto_read_budget,
            ..Self::default()
        }
    }

    fn remaining_budget(&self) -> u64 {
        self.auto_read_budget
            .saturating_sub(self.auto_read_consumed)
    }
}

/// Input to `mark_read_required`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct MarkParams {
    /// Absolute path to the file.
    pub file_path: PathBuf,
    /// 0-based line offset.
    #[serde(default)]
    pub offset: Option<usize>,
    /// Maximum number of lines to inject.
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Input to `add_reference`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ReferenceParams {
    /// Absolute path to the file.
    pub file_path: PathBuf,
}

/// Input to `write_summary`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct SummaryParams {
    /// Full structured summary text (overwrites any previous call).
    pub text: String,
}

const MARK_DESCRIPTION: &str = "Inject a UTF-8 text file's contents into the compacted context so the \
next session starts with it already read. Images and binary files are rejected; use add_reference \
for those so they can be fetched on demand. Optionally specify `offset` (0-based line) and `limit` \
(line count) to inject only a slice. Counts against `auto_read_budget`; overflow returns an error \
and the mark is not recorded.";

const REFERENCE_DESCRIPTION: &str = "Record a Workdir-relative file path as a named reference in \
the compacted context without injecting its contents. Use for files that are contextually \
relevant but whose current content the next session can fetch on demand.";

const SUMMARY_DESCRIPTION: &str = "Provide the final structured summary text. Subsequent calls \
replace the previous content; only the last call is used. Must be called before the compact run \
ends or compaction fails.";

fn is_supported_image(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(&[0xff, 0xd8, 0xff])
        || bytes.starts_with(b"GIF87a")
        || bytes.starts_with(b"GIF89a")
        || (bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP")
}

struct MarkReadRequiredTool {
    session: WorkdirSessionHandle,
    ctx: Arc<Mutex<CompactWorkerContext>>,
}

#[async_trait]
impl Tool for MarkReadRequiredTool {
    async fn execute(
        &self,
        input_json: &str,
        _ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: MarkParams = serde_json::from_str(input_json).map_err(|e| {
            ToolError::InvalidArgument(format!("invalid mark_read_required input: {e}"))
        })?;

        // Read through the shared WorkdirSession so scope and I/O errors surface the
        // same way the regular `read_file` tool does.
        let path = WorkdirPath::new(params.file_path.to_string_lossy())
            .map_err(|error| ToolError::InvalidArgument(error.to_string()))?;
        let result = self
            .session
            .read(ReadRequest {
                path,
                offset: params.offset.unwrap_or(0),
                limit: params.limit.unwrap_or(usize::MAX),
                max_bytes: 4 * 1024 * 1024,
            })
            .await
            .map_err(|e| ToolError::ExecutionFailed(format!("read failed: {e}")))?;
        if result.truncated {
            return Err(ToolError::ExecutionFailed(
                "file is too large for auto-read; use add_reference so the next session can fetch it on demand"
                    .to_string(),
            ));
        }
        if is_supported_image(&result.bytes) {
            return Err(ToolError::ExecutionFailed(
                "image files cannot be injected into compacted context; use add_reference so the next session can call ViewImage on demand"
                    .to_string(),
            ));
        }
        let text = std::str::from_utf8(&result.bytes).map_err(|_| {
            ToolError::ExecutionFailed(
                "binary files cannot be injected into compacted context; use add_reference so the next session can fetch them on demand"
                    .to_string(),
            )
        })?;
        let estimated_tokens = estimate_tokens(text.len());

        let mut guard = self.ctx.lock().expect("compact worker context poisoned");
        let budget = guard.auto_read_budget;
        let would_consume = guard.auto_read_consumed.saturating_add(estimated_tokens);
        if budget > 0 && would_consume > budget {
            return Err(ToolError::ExecutionFailed(format!(
                "auto-read budget exhausted ({budget} tokens). Remove an existing mark or use \
                 add_reference instead."
            )));
        }
        guard.read_required.push(ReadRequirement {
            path: params.file_path.clone(),
            offset: params.offset,
            limit: params.limit,
        });
        guard.auto_read_consumed = would_consume;
        let remaining = guard.remaining_budget();
        drop(guard);

        let mut summary = format!(
            "Marked {} for auto-read (≈{estimated_tokens} tokens). \
             Budget: {remaining}/{budget} tokens remaining.",
            params.file_path.display()
        );
        if budget > 0 && remaining * 2 <= budget {
            summary.push_str(
                "\nNote: auto-read budget is at least half consumed. \
                 Consider calling write_summary and finishing up soon.",
            );
        }
        Ok(ToolOutput {
            summary,
            content: None,

            attachments: Vec::new(),
        })
    }
}

struct AddReferenceTool {
    ctx: Arc<Mutex<CompactWorkerContext>>,
}

#[async_trait]
impl Tool for AddReferenceTool {
    async fn execute(
        &self,
        input_json: &str,
        _ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: ReferenceParams = serde_json::from_str(input_json)
            .map_err(|e| ToolError::InvalidArgument(format!("invalid add_reference input: {e}")))?;
        let mut guard = self.ctx.lock().expect("compact worker context poisoned");
        if !guard
            .references
            .iter()
            .any(|p| p.as_path() == params.file_path.as_path())
        {
            guard.references.push(params.file_path.clone());
        }
        Ok(ToolOutput {
            summary: format!("Added reference {}", params.file_path.display()),
            content: None,

            attachments: Vec::new(),
        })
    }
}

struct WriteSummaryTool {
    ctx: Arc<Mutex<CompactWorkerContext>>,
}

#[async_trait]
impl Tool for WriteSummaryTool {
    async fn execute(
        &self,
        input_json: &str,
        _ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let params: SummaryParams = serde_json::from_str(input_json)
            .map_err(|e| ToolError::InvalidArgument(format!("invalid write_summary input: {e}")))?;
        let mut guard = self.ctx.lock().expect("compact worker context poisoned");
        let overwritten = guard.summary.is_some();
        guard.summary = Some(params.text);
        drop(guard);
        let note = if overwritten {
            "Summary replaced."
        } else {
            "Summary recorded."
        };
        Ok(ToolOutput {
            summary: note.to_string(),
            content: None,

            attachments: Vec::new(),
        })
    }
}

pub(crate) fn mark_read_required_tool(
    session: WorkdirSessionHandle,
    ctx: Arc<Mutex<CompactWorkerContext>>,
) -> ToolDefinition {
    Arc::new(move || {
        let schema = schemars::schema_for!(MarkParams);
        let schema_value = serde_json::to_value(schema).unwrap_or(serde_json::json!({}));
        let meta = ToolMeta::new("mark_read_required")
            .description(MARK_DESCRIPTION)
            .input_schema(schema_value);
        let tool: Arc<dyn Tool> = Arc::new(MarkReadRequiredTool {
            session: session.clone(),
            ctx: ctx.clone(),
        });
        (meta, tool)
    })
}

pub(crate) fn add_reference_tool(ctx: Arc<Mutex<CompactWorkerContext>>) -> ToolDefinition {
    Arc::new(move || {
        let schema = schemars::schema_for!(ReferenceParams);
        let schema_value = serde_json::to_value(schema).unwrap_or(serde_json::json!({}));
        let meta = ToolMeta::new("add_reference")
            .description(REFERENCE_DESCRIPTION)
            .input_schema(schema_value);
        let tool: Arc<dyn Tool> = Arc::new(AddReferenceTool { ctx: ctx.clone() });
        (meta, tool)
    })
}

pub(crate) fn write_summary_tool(ctx: Arc<Mutex<CompactWorkerContext>>) -> ToolDefinition {
    Arc::new(move || {
        let schema = schemars::schema_for!(SummaryParams);
        let schema_value = serde_json::to_value(schema).unwrap_or(serde_json::json!({}));
        let meta = ToolMeta::new("write_summary")
            .description(SUMMARY_DESCRIPTION)
            .input_schema(schema_value);
        let tool: Arc<dyn Tool> = Arc::new(WriteSummaryTool { ctx: ctx.clone() });
        (meta, tool)
    })
}

#[derive(Clone)]
pub(crate) struct CompactionOutputFeature {
    session: Option<WorkdirSessionHandle>,
    tracker: tools::Tracker,
    context: Arc<Mutex<CompactWorkerContext>>,
    budget: Option<Arc<CompactionBudget>>,
}

impl CompactionOutputFeature {
    pub(crate) fn new(
        session: Option<WorkdirSessionHandle>,
        tracker: tools::Tracker,
        context: Arc<Mutex<CompactWorkerContext>>,
    ) -> Self {
        Self {
            session,
            tracker,
            context,
            budget: None,
        }
    }

    pub(crate) fn with_budget(mut self, budget: CompactionBudget) -> Self {
        self.budget = Some(Arc::new(budget));
        self
    }
}

impl FeatureModule for CompactionOutputFeature {
    fn descriptor(&self) -> FeatureDescriptor {
        let descriptor = FeatureDescriptor::builtin("compaction-output", "Compaction Output")
            .with_description("Read-only Workdir access and bounded compaction output decisions.")
            .with_tool(ToolDeclaration::new("add_reference", REFERENCE_DESCRIPTION))
            .with_tool(ToolDeclaration::new("write_summary", SUMMARY_DESCRIPTION));
        let descriptor = if self.budget.is_some() {
            descriptor
                .with_hook(HookDeclaration::new(
                    "input-budget",
                    FeatureHookPoint::RequestReady,
                ))
                .with_hook(HookDeclaration::new(
                    "final-reserve",
                    FeatureHookPoint::PreToolCall,
                ))
        } else {
            descriptor
        };
        if self.session.is_some() {
            descriptor
                .with_tool(ToolDeclaration::new("Read", "Read a Workdir file."))
                .with_tool(ToolDeclaration::new("mark_read_required", MARK_DESCRIPTION))
        } else {
            descriptor
        }
    }

    fn install(&self, context: &mut FeatureInstallContext<'_>) -> Result<(), FeatureInstallError> {
        if let Some(budget) = &self.budget {
            context.hooks().add_request_ready(
                "input-budget",
                HookExecutionPolicy::fail_closed(),
                CompactionBudgetHook(budget.clone()),
            )?;
            context
                .hooks()
                .add_pre_tool_call("final-reserve", CompactionBudgetHook(budget.clone()))?;
        }
        if let Some(session) = &self.session {
            context.tools().register(ToolContribution::new(
                "Read",
                tools::read_tool(session.clone(), self.tracker.clone()),
            ))?;
            context.tools().register(ToolContribution::new(
                "mark_read_required",
                mark_read_required_tool(session.clone(), self.context.clone()),
            ))?;
        }
        context.tools().register(ToolContribution::new(
            "add_reference",
            add_reference_tool(self.context.clone()),
        ))?;
        context.tools().register(ToolContribution::new(
            "write_summary",
            write_summary_tool(self.context.clone()),
        ))?;
        Ok(())
    }
}

/// Feature-owned policy. Host request accounting and durable notifications remain
/// generic; warning text and the exploration reserve belong only to this Feature.
pub(crate) struct CompactionBudget {
    max_input_tokens: u64,
    finish_warning_remaining_tokens: u64,
    final_reserve_tokens: u64,
    warning_sent: AtomicBool,
    last_request: Mutex<Option<RequestInputBudget>>,
    failure_capture: super::diagnostic::CompactFailureCapture,
}

impl CompactionBudget {
    pub(crate) fn new(
        max_input_tokens: u64,
        finish_warning_remaining_tokens: u64,
        final_reserve_tokens: u64,
    ) -> Self {
        Self {
            max_input_tokens,
            finish_warning_remaining_tokens,
            final_reserve_tokens,
            warning_sent: AtomicBool::new(false),
            last_request: Mutex::new(None),
            failure_capture: Default::default(),
        }
    }

    pub(crate) fn with_failure_capture(
        mut self,
        capture: super::diagnostic::CompactFailureCapture,
    ) -> Self {
        self.failure_capture = capture;
        self
    }
}

struct CompactionBudgetHook(Arc<CompactionBudget>);

#[async_trait]
impl Hook<RequestReady> for CompactionBudgetHook {
    async fn call(
        &self,
        context: &RequestReadyContext,
    ) -> Result<HookRequestReadyAction, HookError> {
        let policy = &self.0;
        let budget = context.enforce_input_limit(policy.max_input_tokens)?;
        *policy
            .last_request
            .lock()
            .expect("compaction budget poisoned") = Some(budget.clone());
        let input_tokens = budget.input_tokens();
        if input_tokens > policy.max_input_tokens {
            policy
                .failure_capture
                .record(super::diagnostic::CompactDiagnostic::budget(
                    "input_budget_exceeded",
                    input_tokens,
                    policy.max_input_tokens,
                ));
            return Ok(HookRequestReadyAction::Cancel(format!(
                "compact worker input occupancy (including mandatory full initial summary) exceeded {} tokens; no summary was truncated",
                policy.max_input_tokens,
            )));
        }
        let remaining = budget.remaining_tokens();
        let should_warn = (policy.finish_warning_remaining_tokens > 0
            && remaining <= policy.finish_warning_remaining_tokens)
            || (policy.final_reserve_tokens > 0 && remaining <= policy.final_reserve_tokens);
        if !should_warn || policy.warning_sent.load(Ordering::Acquire) {
            return Ok(HookRequestReadyAction::Continue);
        }
        let message = format!(
            "[Compact worker budget warning]\n\ncompact worker context budget is low ({remaining}/{} tokens remaining). \
             Stop broad exploration now, read only if absolutely necessary, then call \
             `write_summary` with the final structured summary. Preserve ongoing goals and \
             user directives from the full initial summary and segment. Compress duplicate \
             explanations and old work details first, not scope, prohibitions, completion \
             conditions or exception-reporting duties. Apply explicit later changes/retractions \
             and retain uncertainty; recovery procedures and recent progress do not replace \
             the original request.",
            policy.max_input_tokens,
        );
        if let Err(error) = context.notify(message) {
            if error.category != HookErrorCategory::InvalidInput {
                return Err(error);
            }
            policy
                .failure_capture
                .record(super::diagnostic::CompactDiagnostic::new(
                    "budget_warning_does_not_fit",
                ));
            return Ok(HookRequestReadyAction::Cancel(
                "compact worker input occupancy cannot fit budget warning alongside mandatory full input; no summary was truncated".into(),
            ));
        }
        // Accepted means queued, not delivered or obeyed. Host retains queued
        // notifications on render/commit failure through the normal NotifyBuffer.
        policy.warning_sent.store(true, Ordering::Release);
        Ok(HookRequestReadyAction::Continue)
    }
}

#[async_trait]
impl Hook<PreToolCall> for CompactionBudgetHook {
    async fn call(&self, call: &ToolCallSummary) -> Result<HookPreToolAction, HookError> {
        if self.0.final_reserve_tokens == 0 || call.tool_name == "write_summary" {
            return Ok(HookPreToolAction::Continue);
        }
        let guard = self
            .0
            .last_request
            .lock()
            .expect("compaction budget poisoned");
        let Some(budget) = guard.as_ref() else {
            return Err(HookError::new(
                HookErrorCategory::Dependency,
                "request budget was not prepared before tool execution",
            ));
        };
        if budget.remaining_tokens() > self.0.final_reserve_tokens {
            return Ok(HookPreToolAction::Continue);
        }
        Ok(HookPreToolAction::Deny(
            "compact worker final reserve reached; do not perform more exploratory tool reads. Call `write_summary` now.".into(),
        ))
    }
}

/// Crude bytes→tokens estimate; good enough for budget accounting.
fn estimate_tokens(bytes: usize) -> u64 {
    (bytes as u64).div_ceil(4)
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifest::Scope;

    fn make_fs(tmp: &std::path::Path) -> WorkdirSessionHandle {
        let scope = Scope::writable(tmp.to_path_buf()).unwrap();
        Arc::new(LocalWorkdirSession::new(scope, tmp.to_path_buf()))
    }

    fn ready(input_tokens: u64) -> RequestReadyContext {
        RequestReadyContext::new(
            input_tokens,
            true,
            None,
            crate::prompt::catalog::PromptCatalog::builtins_only().unwrap(),
            true,
        )
    }

    #[tokio::test]
    async fn compaction_budget_warns_once_and_preserves_final_tool_reserve() {
        let policy = Arc::new(CompactionBudget::new(1000, 1000, 850));
        let hook = CompactionBudgetHook(policy.clone());
        let context = ready(100);
        assert_eq!(
            Hook::<RequestReady>::call(&hook, &context).await.unwrap(),
            HookRequestReadyAction::Continue
        );
        assert_eq!(context.take_notifications().len(), 1);
        assert!(
            policy
                .last_request
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .remaining_tokens()
                < 900,
            "the wrapped warning itself must consume reserve"
        );
        let call = |name: &str| ToolCallSummary {
            call_id: "call".into(),
            tool_name: name.into(),
            arguments: serde_json::json!({}),
        };
        assert!(matches!(
            Hook::<PreToolCall>::call(&hook, &call("Read"))
                .await
                .unwrap(),
            HookPreToolAction::Deny(_)
        ));
        assert_eq!(
            Hook::<PreToolCall>::call(&hook, &call("write_summary"))
                .await
                .unwrap(),
            HookPreToolAction::Continue
        );
        let next = ready(500);
        assert_eq!(
            Hook::<RequestReady>::call(&hook, &next).await.unwrap(),
            HookRequestReadyAction::Continue
        );
        assert!(next.take_notifications().is_empty());
    }

    #[tokio::test]
    async fn compaction_budget_cancels_overflow_without_truncating_input_or_marking_warning_sent() {
        for (input, maximum) in [(101, 100), (10, 100)] {
            let policy = Arc::new(CompactionBudget::new(maximum, maximum, 0));
            let context = ready(input);
            assert!(
                matches!(Hook::<RequestReady>::call(&CompactionBudgetHook(policy.clone()), &context).await.unwrap(),
                HookRequestReadyAction::Cancel(reason) if reason.contains("no summary was truncated"))
            );
            assert!(!policy.warning_sent.load(Ordering::Acquire));
            assert!(context.take_notifications().is_empty());
        }
    }

    #[tokio::test]
    async fn mark_read_required_records_and_deducts_budget() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("hello.txt");
        std::fs::write(&path, "hello world\n").unwrap();

        let ctx = Arc::new(Mutex::new(CompactWorkerContext::with_budget(1_000)));
        let tool: Arc<dyn Tool> = Arc::new(MarkReadRequiredTool {
            session: make_fs(tmp.path()),
            ctx: ctx.clone(),
        });
        let input = serde_json::json!({ "file_path": path.file_name().unwrap().to_str().unwrap() })
            .to_string();
        let out = tool.execute(&input, Default::default()).await.unwrap();

        assert!(out.summary.starts_with("Marked"));
        let guard = ctx.lock().unwrap();
        assert_eq!(guard.read_required.len(), 1);
        assert!(guard.auto_read_consumed > 0);
        assert!(guard.auto_read_consumed <= 1_000);
    }

    #[tokio::test]
    async fn mark_read_required_rejects_images_without_recording_auto_read() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("screen.png");
        std::fs::write(&path, b"\x89PNG\r\n\x1a\nbody").unwrap();

        let ctx = Arc::new(Mutex::new(CompactWorkerContext::with_budget(1_000)));
        let tool: Arc<dyn Tool> = Arc::new(MarkReadRequiredTool {
            session: make_fs(tmp.path()),
            ctx: ctx.clone(),
        });
        let input = serde_json::json!({ "file_path": "screen.png" }).to_string();

        let error = tool.execute(&input, Default::default()).await.unwrap_err();

        assert!(error.to_string().contains("use add_reference"));
        let guard = ctx.lock().unwrap();
        assert!(guard.read_required.is_empty());
        assert_eq!(guard.auto_read_consumed, 0);
    }

    #[tokio::test]
    async fn mark_read_required_rejects_non_utf8_binary() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("data.bin");
        std::fs::write(&path, [0xff, 0xfe, 0xfd]).unwrap();

        let ctx = Arc::new(Mutex::new(CompactWorkerContext::with_budget(1_000)));
        let tool: Arc<dyn Tool> = Arc::new(MarkReadRequiredTool {
            session: make_fs(tmp.path()),
            ctx: ctx.clone(),
        });
        let input = serde_json::json!({ "file_path": "data.bin" }).to_string();

        let error = tool.execute(&input, Default::default()).await.unwrap_err();

        assert!(error.to_string().contains("use add_reference"));
        assert!(ctx.lock().unwrap().read_required.is_empty());
    }

    #[tokio::test]
    async fn mark_read_required_rejects_over_budget() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("big.txt");
        std::fs::write(&path, "x".repeat(4_096)).unwrap(); // ≈1024 tokens

        let ctx = Arc::new(Mutex::new(CompactWorkerContext::with_budget(100)));
        let tool: Arc<dyn Tool> = Arc::new(MarkReadRequiredTool {
            session: make_fs(tmp.path()),
            ctx: ctx.clone(),
        });
        let input = serde_json::json!({ "file_path": path.file_name().unwrap().to_str().unwrap() })
            .to_string();
        let res = tool.execute(&input, Default::default()).await;

        assert!(matches!(res, Err(ToolError::ExecutionFailed(_))));
        let guard = ctx.lock().unwrap();
        assert!(guard.read_required.is_empty());
        assert_eq!(guard.auto_read_consumed, 0);
    }

    #[tokio::test]
    async fn write_summary_overwrites_previous_call() {
        let ctx = Arc::new(Mutex::new(CompactWorkerContext::with_budget(0)));
        let tool: Arc<dyn Tool> = Arc::new(WriteSummaryTool { ctx: ctx.clone() });

        let first = serde_json::json!({ "text": "first" }).to_string();
        let out1 = tool.execute(&first, Default::default()).await.unwrap();
        assert!(out1.summary.contains("recorded"));

        let second = serde_json::json!({ "text": "second" }).to_string();
        let out2 = tool.execute(&second, Default::default()).await.unwrap();
        assert!(out2.summary.contains("replaced"));

        assert_eq!(ctx.lock().unwrap().summary.as_deref(), Some("second"));
    }

    #[tokio::test]
    async fn add_reference_deduplicates() {
        let ctx = Arc::new(Mutex::new(CompactWorkerContext::with_budget(0)));
        let tool: Arc<dyn Tool> = Arc::new(AddReferenceTool { ctx: ctx.clone() });

        let p = "/abs/path.rs";
        let input = serde_json::json!({ "file_path": p }).to_string();
        tool.execute(&input, Default::default()).await.unwrap();
        tool.execute(&input, Default::default()).await.unwrap();

        let guard = ctx.lock().unwrap();
        assert_eq!(guard.references.len(), 1);
        assert_eq!(guard.references[0], PathBuf::from(p));
    }
}
