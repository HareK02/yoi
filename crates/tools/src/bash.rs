//! Bash Tool using WorkdirSession command capability.
//!
//! Workdir owns launch and byte transport; Bash owns bounded preview and retained evidence.
//! Bash is not a sandbox; the Runtime process and OS user define the execution boundary.
//! Per-execution handles and nonces prevent cancellation of another command. Dropping a future
//! does not confirm termination. Registrations remain during bounded cancellation/drain cleanup;
//! an unconfirmed provider outcome leaves partial evidence, never a fabricated terminal fence.
//!
//! Long commands remain one supervised Tool execution instead of becoming detached jobs.
//! The finite command lifetime is independent of bounded output observations: quiet
//! successful reads renew observation, while failed/hung reads spend a finite retry budget
//! and enter cancel/drain cleanup. Console telemetry does not own lossless collection.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crate::bash_output::{BashOutputMetadata, BashOutputView, BashOutputWriter};
use agen::tool::{Tool, ToolDefinition, ToolError, ToolMeta, ToolOutput};
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use workdir::{
    CommandHandle, CommandOutputRequest, CommandRequest, WorkdirPath, WorkdirSessionHandle,
    WorkdirSessionRouter,
};

mod cleanup;

#[cfg(test)]
mod tests;

const DEFAULT_TIMEOUT_SECS: u64 = 120;
// The provider enforces the same finite lifetime; this is not a read/RPC timeout.
const MAX_TIMEOUT_SECS: u64 = workdir::MAX_COMMAND_TIMEOUT_SECS;
const OBSERVATION_GRACE_SECS: u64 = 30;
const READ_TIMEOUT_SECS: u64 = 15;
const INLINE_BYTE_BUDGET: usize = 12 * 1024;

#[derive(Debug, Deserialize, JsonSchema)]
struct BashParams {
    /// Worker-local alias of the Workdir attachment to use.
    #[serde(default)]
    target_workdir: Option<String>,
    /// Directory in which to execute the command.
    // Keep provider path-coordinate documentation out of the model-facing schema.
    #[schemars(with = "String")]
    cwd: WorkdirPath,
    command: String,
    /// Command execution lifetime in seconds (not milliseconds or an output-read wait).
    /// Omitted/null uses 120 seconds. Allowed: 1..=86400 (24 hours); invalid values are rejected, never clamped.
    #[serde(default)]
    #[schemars(range(min = 1, max = MAX_TIMEOUT_SECS))]
    timeout: Option<u64>,
}

pub struct BashTool {
    router: Arc<WorkdirSessionRouter>,
    output: BashOutputView,
    state: Arc<Mutex<BashExecutionState>>,
}

#[derive(Clone)]
struct ActiveCommand {
    call_id: String,
    execution_nonce: u64,
    session: WorkdirSessionHandle,
    handle: CommandHandle,
    cancellation: Arc<Mutex<Cancellation>>,
}

// One observation per registered command. An acknowledgement may arrive after
// the result snapshot; neither the request nor its reply is a terminal fence.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum Cancellation {
    #[default]
    NotRequested,
    Requested,
    Acknowledged,
}

impl ActiveCommand {
    // Mark the request under the registry lock, before awaiting the provider.
    fn request(&self) -> Self {
        let mut observation = self.cancellation.lock().unwrap();
        if *observation == Cancellation::NotRequested {
            *observation = Cancellation::Requested;
        }
        self.clone()
    }

    async fn cancel(self) -> Result<(), ToolError> {
        self.session
            .cancel_command(self.handle)
            .await
            .map_err(|error| {
                crate::WorkdirToolError::operation(
                    workdir::failure::WorkdirFailureOperation::CommandCancel,
                    error,
                )
            })?;
        *self.cancellation.lock().unwrap() = Cancellation::Acknowledged;
        Ok(())
    }
}

#[derive(Default)]
struct BashExecutionState {
    active: HashMap<String, ActiveCommand>,
    cancellation_requested: HashSet<String>,
    // A call-wide request targets this snapshot, not the next matching start.
    starting: HashMap<u64, StartingCommand>,
    next_execution_nonce: u64,
}

struct StartingCommand {
    call_id: String,
    cancel_requested: bool,
}

struct CommandGuard {
    session: WorkdirSessionHandle,
    state: Arc<Mutex<BashExecutionState>>,
    execution_id: String,
    execution_nonce: u64,
    handle: Option<CommandHandle>,
    cursor: u64,
    retained: Option<BashOutputWriter>,
}

impl Drop for CommandGuard {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else {
            // Release registrations even if the start failed or was dropped.
            self.state
                .lock()
                .unwrap()
                .starting
                .remove(&self.execution_nonce);
            return;
        };
        let cleanup = cleanup::Cleanup {
            session: self.session.clone(),
            state: Arc::clone(&self.state),
            execution_id: self.execution_id.clone(),
            execution_nonce: self.execution_nonce,
            handle,
            cursor: self.cursor,
            retained: self
                .retained
                .take()
                .expect("started command owns output writer"),
        };
        tokio::spawn(cleanup.run());
    }
}

// Output pages are replayable only with the exact same command/cursor/limit.
// Retry read transport failures, never command start, and cap both attempts and
// backoff. The caller's deadline bounds a disconnected or unresponsive provider.
async fn command_page(
    session: &workdir::WorkdirSessionHandle,
    request: CommandOutputRequest,
) -> Result<workdir::CommandOutput, workdir::WorkdirError> {
    for attempt in 0..3 {
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(READ_TIMEOUT_SECS),
            session.command_output(request.clone()),
        )
        .await
        .unwrap_or_else(|_| {
            Err(workdir::WorkdirError::OutcomeUnknown(
                "command output observation wait expired; execution outcome is unknown".into(),
            )
            .with_failure_reason(workdir::WorkdirFailureReason::ProviderOperationTimeout))
        });
        match result {
            Err(error)
                if attempt < 2
                    && error.host_authorization().is_none()
                    && matches!(
                        error.classification_source(),
                        workdir::WorkdirError::Transport(_)
                            | workdir::WorkdirError::Unavailable(_)
                            | workdir::WorkdirError::OutcomeUnknown(_)
                    ) =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(100 << attempt)).await;
            }
            result => return result,
        }
    }
    unreachable!("bounded retry loop returns its last result")
}

// Start retries retain the caller-owned identity and exact request. Providers must
// deduplicate that identity before launch; never allocate a replacement on response loss.
async fn command_start(
    session: &WorkdirSessionHandle,
    request: CommandRequest,
) -> Result<CommandHandle, workdir::WorkdirError> {
    for attempt in 0..3 {
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            session.start_command(request.clone()),
        )
        .await
        .unwrap_or_else(|_| {
            Err(
                workdir::WorkdirError::OutcomeUnknown("command start observation expired".into())
                    .with_failure_reason(workdir::WorkdirFailureReason::ProviderOperationTimeout),
            )
        });
        match result {
            Err(error)
                if attempt < 2
                    && error.host_authorization().is_none()
                    && matches!(
                        error.classification_source(),
                        workdir::WorkdirError::Transport(_)
                            | workdir::WorkdirError::Unavailable(_)
                            | workdir::WorkdirError::OutcomeUnknown(_)
                    ) =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(100 << attempt)).await;
            }
            result => return result,
        }
    }
    unreachable!("bounded start replay returns its last result")
}

impl BashTool {
    pub fn input_schema() -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(BashParams)).expect("Bash schema serialization")
    }

    pub fn new(router: Arc<WorkdirSessionRouter>, output: BashOutputView) -> Self {
        Self {
            router,
            output,
            state: Arc::new(Mutex::new(BashExecutionState::default())),
        }
    }

    pub async fn execute_result(
        &self,
        input_json: &str,
        ctx: agen::tool::ToolExecutionContext,
    ) -> Result<BashResult, ToolError> {
        let params: BashParams = serde_json::from_str(input_json)
            .map_err(|error| ToolError::InvalidArgument(format!("invalid Bash input: {error}")))?;
        let timeout_secs = params.timeout.unwrap_or(DEFAULT_TIMEOUT_SECS);
        if !(1..=MAX_TIMEOUT_SECS).contains(&timeout_secs) {
            return Err(ToolError::InvalidArgument(format!(
                "Bash timeout is in seconds and must be 1..={MAX_TIMEOUT_SECS}; omitted/null defaults to {DEFAULT_TIMEOUT_SECS}s (received {timeout_secs})"
            )));
        }
        let retained = self.output.begin().map_err(ToolError::ExecutionFailed)?;
        let selected = crate::routing::resolve_session(
            &self.router,
            params.target_workdir.as_deref(),
            workdir::WorkdirSessionCapability::Command,
        )?;
        let session = selected.session;
        let execution_id = ctx.execution_id();
        let call_id = ctx.call_id;
        let execution_nonce = {
            let mut state = self.state.lock().unwrap();
            state.next_execution_nonce = state.next_execution_nonce.wrapping_add(1);
            let nonce = state.next_execution_nonce;
            state.starting.insert(
                nonce,
                StartingCommand {
                    call_id: call_id.clone(),
                    cancel_requested: false,
                },
            );
            nonce
        };
        let mut guard = CommandGuard {
            session: session.clone(),
            state: self.state.clone(),
            execution_id: execution_id.clone(),
            execution_nonce,
            handle: None,
            cursor: 0,
            retained: Some(retained),
        };
        let request = CommandRequest {
            start_id: uuid::Uuid::now_v7().to_string(),
            command: params.command,
            timeout_secs,
            transport_byte_budget: self.output.byte_budget(),
            cwd: params.cwd,
            tool_call_id: Some(call_id.clone()),
        };
        // Dropping the caller while start is in flight must not drop ownership
        // between provider admission and local registration. This short owner
        // finishes recovery; an unclaimed returned guard then cancels and drains.
        let cancellation = Arc::new(Mutex::new(Cancellation::NotRequested));
        let startup_cancellation = cancellation.clone();
        let startup = tokio::spawn(workdir::diagnostic::inherit(async move {
            let handle = command_start(&guard.session, request)
                .await
                .map_err(|error| {
                    crate::WorkdirToolError::operation(
                        workdir::failure::WorkdirFailureOperation::CommandStart,
                        error,
                    )
                })?;
            guard.handle = Some(handle.clone());
            let cancel_after_start = {
                let mut state = guard.state.lock().unwrap();
                let active = ActiveCommand {
                    call_id: call_id.clone(),
                    execution_nonce,
                    session: guard.session.clone(),
                    handle: handle.clone(),
                    cancellation: startup_cancellation,
                };
                let exact = state.cancellation_requested.remove(&guard.execution_id);
                let legacy = state
                    .starting
                    .remove(&execution_nonce)
                    .expect("start registration")
                    .cancel_requested;
                let pending = (exact || legacy).then(|| active.request());
                state.active.insert(guard.execution_id.clone(), active);
                pending
            };
            if let Some(active) = cancel_after_start {
                tokio::time::timeout(std::time::Duration::from_secs(2), active.cancel())
                    .await
                    .map_err(|_| {
                        ToolError::ExecutionFailed(
                            "command cancellation observation expired".into(),
                        )
                    })??;
            }
            Ok::<_, ToolError>((guard, handle))
        }));
        let (mut guard, handle) = startup
            .await
            .map_err(|_| ToolError::ExecutionFailed("command startup owner failed".into()))??;
        let mut cursor = 0;
        let mut stdout_preview = Vec::new();
        let mut stderr_preview = Vec::new();
        let mut seen = [0_u64; 2];
        let deadline = tokio::time::Instant::now()
            + std::time::Duration::from_secs(timeout_secs + OBSERVATION_GRACE_SECS);
        let terminal = loop {
            let page = tokio::time::timeout_at(
                deadline,
                command_page(
                    &session,
                    CommandOutputRequest {
                        handle: handle.clone(),
                        cursor,
                        limit: workdir::MAX_COMMAND_READ_BYTES,
                        wait: true,
                    },
                ),
            )
            .await
            .map_err(|_| {
                crate::WorkdirToolError::operation(
                    workdir::failure::WorkdirFailureOperation::CommandOutput,
                    workdir::WorkdirError::OutcomeUnknown("terminal deadline exceeded".into())
                        .with_failure_reason(workdir::WorkdirFailureReason::CommandTerminalMissing),
                )
            })?
            .map_err(|error| {
                crate::WorkdirToolError::operation(
                    workdir::failure::WorkdirFailureOperation::CommandOutput,
                    error,
                )
            })?;
            let mut next = cursor;
            for chunk in &page.chunks {
                if chunk.sequence != next || chunk.bytes.is_empty() {
                    return Err(ToolError::ExecutionFailed(
                        "command byte transport sequence gap".into(),
                    ));
                }
                next = next
                    .checked_add(chunk.bytes.len() as u64)
                    .filter(|n| *n <= self.output.byte_budget())
                    .ok_or_else(|| {
                        ToolError::ExecutionFailed(
                            "command byte transport exceeds delivery budget".into(),
                        )
                    })?;
                let index = if chunk.stream == workdir::CommandStream::Stdout {
                    0
                } else {
                    1
                };
                if chunk.offset != seen[index] {
                    return Err(ToolError::ExecutionFailed(
                        "command byte transport offset gap".into(),
                    ));
                }
                seen[index] += chunk.bytes.len() as u64;
                guard
                    .retained
                    .as_mut()
                    .unwrap()
                    .append_chunk(chunk)
                    .map_err(ToolError::ExecutionFailed)?;
                let available =
                    INLINE_BYTE_BUDGET.saturating_sub(stdout_preview.len() + stderr_preview.len());
                let preview = if index == 0 {
                    &mut stdout_preview
                } else {
                    &mut stderr_preview
                };
                preview.extend_from_slice(&chunk.bytes[..available.min(chunk.bytes.len())]);
            }
            if page.next_cursor != next {
                return Err(ToolError::ExecutionFailed(
                    "command byte transport cursor does not fence the page".into(),
                ));
            }
            // A successful empty bounded read observes a live, silent command.
            // Pace providers that return immediately; silence is not transport failure.
            if page.chunks.is_empty() && page.terminal.is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            cursor = page.next_cursor;
            guard.cursor = cursor;
            if let Some(terminal) = page.terminal {
                break terminal;
            }
        };
        let metadata = guard
            .retained
            .as_mut()
            .unwrap()
            .finish_transport(&terminal)
            .map_err(ToolError::ExecutionFailed)?;
        {
            let mut state = self.state.lock().unwrap();
            let owns_registration = state
                .active
                .get(&execution_id)
                .is_some_and(|active| active.execution_nonce == execution_nonce);
            if owns_registration {
                state.active.remove(&execution_id);
            }
        }
        guard.handle = None;
        let cancellation = *cancellation.lock().unwrap();
        let cancelled = terminal.status == workdir::CommandStatus::Cancelled;
        // Summary survives content pruning. Keep the confirmed facts there,
        // never a command excerpt, provider prose or bytes from either stream.
        let mut summary = match terminal.status {
            workdir::CommandStatus::Cancelled => "$ Bash (cancelled)".to_owned(),
            workdir::CommandStatus::TimedOut => format!("$ Bash (timed out after {timeout_secs}s)"),
            workdir::CommandStatus::Failed => "$ Bash (failed)".to_owned(),
            workdir::CommandStatus::Completed => "$ Bash (completed)".to_owned(),
            workdir::CommandStatus::Running => unreachable!("validated terminal"),
        };
        if let Some(code) = terminal.exit_code {
            summary.push_str(&format!(" (exit {code})"));
        }
        match cancellation {
            Cancellation::NotRequested => {}
            Cancellation::Requested => {
                summary.push_str(" (cancellation requested; acknowledgement unconfirmed)")
            }
            Cancellation::Acknowledged => summary.push_str(" (cancellation request acknowledged)"),
        }
        if let Some(signal) = terminal.signal {
            summary.push_str(&format!(" (signal {signal})"));
        }
        if matches!(
            terminal.resource_outcome,
            Some(workdir::CommandResourceOutcome::SetupUnconfirmed { .. })
        ) {
            summary.push_str(" (command isolation unconfirmed)");
        }
        match terminal.resource_outcome {
            Some(
                workdir::CommandResourceOutcome::SetupUnconfirmed {
                    oom,
                    cleanup_confirmed,
                }
                | workdir::CommandResourceOutcome::Systemd {
                    oom,
                    cleanup_confirmed,
                },
            ) => {
                if oom == workdir::CommandOomObservation::SystemdOomKill {
                    summary.push_str(" (OOM killed: systemd unit evidence)");
                }
                if !cleanup_confirmed {
                    summary.push_str(" (unit cleanup unconfirmed)");
                }
            }
            _ => {}
        }
        if matches!(
            terminal.output_collection,
            workdir::CommandOutputCollection::Incomplete { .. }
        ) {
            summary.push_str(" (output incomplete)");
        }
        Ok(BashResult {
            summary,
            stdout_preview: String::from_utf8_lossy(&stdout_preview).into_owned(),
            stderr_preview: String::from_utf8_lossy(&stderr_preview).into_owned(),
            preview_omitted: terminal.stdout_bytes.saturating_add(terminal.stderr_bytes)
                > (stdout_preview.len() + stderr_preview.len()) as u64,
            metadata,
            timeout_secs,
            cancelled,
            cancellation,
        })
    }
}

#[derive(Debug, Serialize)]
pub struct BashResult {
    pub summary: String,
    pub stdout_preview: String,
    pub stderr_preview: String,
    pub preview_omitted: bool,
    pub metadata: BashOutputMetadata,
    /// Validated execution lifetime, distinct from bounded observation waits.
    pub timeout_secs: u64,
    /// True only for a validated Cancelled command terminal.
    pub cancelled: bool,
    cancellation: Cancellation,
}

impl BashResult {
    /// Both Tool and native WIP callers must interrupt without claiming that
    /// a command whose terminal won the race was stopped by cancellation.
    pub fn check_interruption(&self) -> Result<(), ToolError> {
        if self.cancelled {
            Err(ToolError::Cancelled(self.tool_output()))
        } else if self.cancellation != Cancellation::NotRequested
            || self.metadata.terminal.status == Some(workdir::CommandStatus::TimedOut)
        {
            Err(ToolError::Interrupted(self.tool_output()))
        } else {
            Ok(())
        }
    }

    pub fn stdout_source(&self) -> crate::ReadSource {
        crate::ReadSource::BashOutput {
            output_id: self.metadata.id.clone(),
            stream: workdir::CommandStream::Stdout,
        }
    }
    pub fn stderr_source(&self) -> crate::ReadSource {
        crate::ReadSource::BashOutput {
            output_id: self.metadata.id.clone(),
            stream: workdir::CommandStream::Stderr,
        }
    }
    pub fn stdout_entry(&self) -> String {
        format!("/bash-output/{}/stdout", self.metadata.id)
    }
    pub fn stderr_entry(&self) -> String {
        format!("/bash-output/{}/stderr", self.metadata.id)
    }
    pub fn order_entry(&self) -> String {
        format!("/bash-output/{}/order", self.metadata.id)
    }
    pub fn tool_output(&self) -> ToolOutput {
        let content = serde_json::json!({
            "stdout_preview": self.stdout_preview, "stderr_preview": self.stderr_preview,
            "stdout_source": self.stdout_source(), "stderr_source": self.stderr_source(),
            "preview_omitted": self.preview_omitted, "output": self.metadata,
            "timeout_secs": self.timeout_secs,
            "cancellation_requested": self.cancellation != Cancellation::NotRequested,
            "cancel_acknowledged": self.cancellation == Cancellation::Acknowledged,
            "stdout_entry": self.stdout_entry(), "stderr_entry": self.stderr_entry(), "order_entry": self.order_entry(),
        });
        ToolOutput {
            summary: self.summary.clone(),
            content: Some(content.to_string()),
            attachments: vec![],
        }
    }
}

#[async_trait]
impl Tool for BashTool {
    async fn execute(
        &self,
        input: &str,
        ctx: agen::tool::ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        let result = self.execute_result(input, ctx).await?;
        result.check_interruption()?;
        Ok(result.tool_output())
    }

    async fn cancel(&self, call_id: &str) -> Result<(), ToolError> {
        let handles = {
            let mut state = self.state.lock().unwrap();
            for start in state
                .starting
                .values_mut()
                .filter(|start| start.call_id == call_id)
            {
                start.cancel_requested = true;
            }
            state
                .active
                .values()
                .filter(|active| active.call_id == call_id)
                .map(ActiveCommand::request)
                .collect::<Vec<_>>()
        };
        // A slow or failed acknowledgement must not prevent sibling requests.
        let replies =
            futures::future::join_all(handles.into_iter().map(ActiveCommand::cancel)).await;
        replies.into_iter().collect()
    }

    async fn cancel_execution(
        &self,
        ctx: &agen::tool::ToolExecutionContext,
    ) -> Result<(), ToolError> {
        let execution_id = ctx.execution_id();
        let handle = {
            let mut state = self.state.lock().unwrap();
            if let Some(active) = state.active.get(&execution_id) {
                active.request()
            } else {
                state.cancellation_requested.insert(execution_id);
                return Ok(());
            }
        };
        handle.cancel().await
    }
}

pub fn bash_tool(session: WorkdirSessionHandle, output: BashOutputView) -> ToolDefinition {
    routed_bash_tool(crate::routing::singleton_router(session), output)
}

pub fn routed_bash_tool(
    router: Arc<WorkdirSessionRouter>,
    output: BashOutputView,
) -> ToolDefinition {
    Arc::new(move || {
        let meta = ToolMeta::new("Bash")
            .description("Execute a shell command in one selected Workdir. Workdir owns launch, lossless bounded byte transport, timeout and cancel; Bash owns preview, quota-limited ephemeral output and read-only virtual references. Pass stdout_source or stderr_source unchanged as Read.source for bounded follow-up lines without a Workdir. References expire and require current output visibility; WIP entry references remain separate. This is not a sandbox.")
            .input_schema(BashTool::input_schema());
        let tool: Arc<dyn Tool> = Arc::new(BashTool::new(router.clone(), output.clone()));
        (meta, crate::workdir_audit::with_receipts(tool))
    })
}
