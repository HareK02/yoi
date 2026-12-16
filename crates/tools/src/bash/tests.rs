//! Component tests use the production Bash router, collector and retained store.
//! Only the provider is substituted so silent execution and transport deadlines can
//! advance deterministically; real process/HTTP coverage lives in tools integration.

use super::*;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use workdir::*;

mod immediate;
mod terminal;

#[derive(Debug)]
enum OutputMode {
    Delayed,
    Hung,
    Immediate(Arc<immediate::Pages>),
    Terminal { page: CommandOutput, hold: bool },
}

#[derive(Debug)]
struct Provider {
    local: LocalWorkdirSession,
    ends_at: tokio::time::Instant,
    timeout: AtomicU64,
    starts: AtomicUsize,
    reads: AtomicUsize,
    cancels: AtomicUsize,
    cancelled_handles: Mutex<Vec<CommandHandle>>,
    entered_output: tokio::sync::Notify,
    output: OutputMode,
    hold_start: std::sync::atomic::AtomicBool,
    entered_start: tokio::sync::Notify,
    release_start: tokio::sync::Notify,
    cancelled: tokio::sync::Notify,
    hold_ack: std::sync::atomic::AtomicBool,
    terminal_observed: tokio::sync::Notify,
}

#[async_trait]
impl WorkdirSession for Provider {
    fn workdir(&self) -> &Workdir {
        self.local.workdir()
    }
    fn capabilities(&self) -> WorkdirSessionCapabilities {
        WorkdirSessionCapabilities::ALL
    }
    async fn stat(&self, _: StatRequest) -> Result<StatResult, WorkdirError> {
        Err(WorkdirError::OperationFailed)
    }
    async fn read(&self, _: ReadRequest) -> Result<ReadResult, WorkdirError> {
        Err(WorkdirError::OperationFailed)
    }
    async fn write(&self, _: WriteRequest) -> Result<WriteResult, WorkdirError> {
        Err(WorkdirError::OperationFailed)
    }
    async fn edit(&self, _: EditRequest) -> Result<EditResult, WorkdirError> {
        Err(WorkdirError::OperationFailed)
    }
    async fn list(&self, _: ListRequest) -> Result<ListResult, WorkdirError> {
        Err(WorkdirError::OperationFailed)
    }
    async fn glob(&self, _: GlobRequest) -> Result<GlobResult, WorkdirError> {
        Err(WorkdirError::OperationFailed)
    }
    async fn grep(&self, _: GrepRequest) -> Result<GrepResult, WorkdirError> {
        Err(WorkdirError::OperationFailed)
    }
    async fn start_command(&self, request: CommandRequest) -> Result<CommandHandle, WorkdirError> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        self.timeout.store(request.timeout_secs, Ordering::SeqCst);
        self.entered_start.notify_one();
        while self.hold_start.load(Ordering::SeqCst) {
            self.release_start.notified().await;
        }
        Ok(if matches!(self.output, OutputMode::Immediate(_)) {
            CommandHandle("owned".into())
        } else {
            CommandHandle(request.start_id)
        })
    }
    async fn command_status(&self, _: CommandHandle) -> Result<CommandStatus, WorkdirError> {
        Ok(CommandStatus::Running)
    }
    async fn command_output(
        &self,
        request: CommandOutputRequest,
    ) -> Result<CommandOutput, WorkdirError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.entered_output.notify_one();
        match &self.output {
            OutputMode::Hung => return std::future::pending().await,
            OutputMode::Terminal { page, hold } => {
                self.terminal_observed.notify_one();
                if *hold {
                    self.cancelled.notified().await;
                }
                return Ok(page.clone());
            }
            OutputMode::Immediate(pages) => {
                let page = pages.read(request, self.cancels.load(Ordering::SeqCst) != 0);
                if page.terminal.is_some() {
                    self.terminal_observed.notify_one();
                }
                return Ok(page);
            }
            OutputMode::Delayed => {}
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        if tokio::time::Instant::now() >= self.ends_at {
            self.terminal_observed.notify_one();
        }
        Ok(CommandOutput {
            chunks: vec![],
            next_cursor: 0,
            terminal: (tokio::time::Instant::now() >= self.ends_at).then_some(CommandTerminal {
                status: CommandStatus::Completed,
                exit_code: Some(0),
                signal: None,
                process_failure: None,
                output_collection: CommandOutputCollection::Complete,
                resource_outcome: Some(CommandResourceOutcome::Unconfined),
                stdout_bytes: 0,
                stderr_bytes: 0,
                stdout_delivered_bytes: 0,
                stderr_delivered_bytes: 0,
                truncation_reason: None,
            }),
        })
    }
    async fn cancel_command(&self, handle: CommandHandle) -> Result<(), WorkdirError> {
        self.cancels.fetch_add(1, Ordering::SeqCst);
        self.cancelled_handles.lock().unwrap().push(handle);
        self.cancelled.notify_one();
        if self.hold_ack.load(Ordering::SeqCst) {
            return std::future::pending().await;
        }
        Ok(())
    }
    async fn close(&self) -> Result<(), WorkdirError> {
        Ok(())
    }
}

fn fixture(duration: u64, hang_reads: bool) -> (tempfile::TempDir, Arc<Provider>, BashTool) {
    fixture_with_output(
        duration,
        if hang_reads {
            OutputMode::Hung
        } else {
            OutputMode::Delayed
        },
    )
}

fn fixture_with_output(
    duration: u64,
    output: OutputMode,
) -> (tempfile::TempDir, Arc<Provider>, BashTool) {
    let dir = tempfile::tempdir().unwrap();
    let provider = Arc::new(Provider {
        local: LocalWorkdirSession::new(
            manifest::Scope::writable(dir.path()).unwrap(),
            dir.path().into(),
        )
        .with_command_host(CommandHost::unconfined())
        .unwrap(),
        ends_at: tokio::time::Instant::now() + std::time::Duration::from_secs(duration),
        timeout: AtomicU64::new(0),
        starts: AtomicUsize::new(0),
        reads: AtomicUsize::new(0),
        cancels: AtomicUsize::new(0),
        cancelled_handles: Default::default(),
        entered_output: Default::default(),
        output,
        hold_start: std::sync::atomic::AtomicBool::new(false),
        entered_start: tokio::sync::Notify::new(),
        release_start: tokio::sync::Notify::new(),
        cancelled: tokio::sync::Notify::new(),
        hold_ack: Default::default(),
        terminal_observed: tokio::sync::Notify::new(),
    });
    let bash = BashTool::new(
        crate::routing::singleton_router(provider.clone()),
        BashOutputView::new(),
    );
    (dir, provider, bash)
}

#[tokio::test(start_paused = true)]
async fn silent_command_beyond_ten_minutes_keeps_observing_until_terminal() {
    let (_dir, provider, bash) = fixture(601, false);
    let started = tokio::time::Instant::now();
    let result = bash
        .execute_result(
            r#"{"cwd":".","command":"silent build","timeout":900}"#,
            Default::default(),
        )
        .await
        .unwrap();
    assert!(started.elapsed() >= std::time::Duration::from_secs(601));
    assert!(provider.reads.load(Ordering::SeqCst) > 32);
    assert_eq!(provider.starts.load(Ordering::SeqCst), 1);
    assert_eq!(provider.cancels.load(Ordering::SeqCst), 0);
    assert_eq!(provider.timeout.load(Ordering::SeqCst), 900);
    assert_eq!(result.timeout_secs, 900);
    assert_eq!(
        result.metadata.terminal.status,
        Some(CommandStatus::Completed)
    );
}

#[tokio::test(start_paused = true)]
async fn timeout_input_bounds_match_schema_and_invalid_values_never_start() {
    let (_dir, provider, bash) = fixture(0, false);
    let validator = jsonschema::validator_for(&BashTool::input_schema()).unwrap();
    for (timeout, expected) in [
        (None, 120),
        (Some(serde_json::Value::Null), 120),
        (Some(1.into()), 1),
        (Some(600.into()), 600),
        (Some(601.into()), 601),
        (Some(MAX_TIMEOUT_SECS.into()), MAX_TIMEOUT_SECS),
    ] {
        let mut input = serde_json::json!({"cwd":".","command":"true"});
        if let Some(timeout) = timeout {
            input["timeout"] = timeout;
        }
        assert!(validator.is_valid(&input), "{input}");
        let result = bash
            .execute_result(&input.to_string(), Default::default())
            .await
            .unwrap();
        assert_eq!(result.timeout_secs, expected);
        assert_eq!(provider.timeout.load(Ordering::SeqCst), expected);
        assert_eq!(
            result
                .tool_output()
                .content
                .map(
                    |s| serde_json::from_str::<serde_json::Value>(&s).unwrap()["timeout_secs"]
                        .clone()
                ),
            Some(expected.into())
        );
    }
    let starts = provider.starts.load(Ordering::SeqCst);
    for timeout in [
        serde_json::json!(0),
        serde_json::json!(MAX_TIMEOUT_SECS + 1),
        serde_json::json!(-1),
        serde_json::json!(1.5),
        serde_json::json!("900"),
    ] {
        let input = serde_json::json!({"cwd":".","command":"must not start", "timeout":timeout});
        assert!(!validator.is_valid(&input), "{input}");
        assert!(matches!(
            bash.execute_result(&input.to_string(), Default::default())
                .await,
            Err(ToolError::InvalidArgument(_))
        ));
    }
    assert_eq!(provider.starts.load(Ordering::SeqCst), starts);
}

#[tokio::test(start_paused = true)]
async fn hung_observation_has_a_short_deadline_and_never_restarts_the_command() {
    let (_dir, provider, bash) = fixture(86400, true);
    let started = tokio::time::Instant::now();
    let error = bash
        .execute_result(
            r#"{"cwd":".","command":"build","timeout":86400}"#,
            Default::default(),
        )
        .await
        .unwrap_err();
    assert!(started.elapsed() < std::time::Duration::from_secs(60));
    assert!(error.to_string().contains("Outcome unknown"), "{error}");
    assert_eq!(provider.starts.load(Ordering::SeqCst), 1);
    tokio::task::yield_now().await;
    assert_eq!(provider.cancels.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn caller_dropped_during_accepted_start_still_registers_cancels_and_drains() {
    let (_dir, provider, bash) = fixture(0, false);
    provider.hold_start.store(true, Ordering::SeqCst);
    let state = bash.state.clone();
    let executing = tokio::spawn(async move {
        bash.execute_result(
            r#"{"cwd":".","command":"build","timeout":900}"#,
            Default::default(),
        )
        .await
    });
    provider.entered_start.notified().await;
    executing.abort();
    assert!(executing.await.unwrap_err().is_cancelled());
    provider.hold_start.store(false, Ordering::SeqCst);
    provider.release_start.notify_one();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        provider.cancelled.notified(),
    )
    .await
    .unwrap();
    // Cleanup is still the owner until its independently observed terminal arrives.
    assert_eq!(provider.starts.load(Ordering::SeqCst), 1);
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        provider.terminal_observed.notified(),
    )
    .await
    .unwrap();
    assert!(state.lock().unwrap().active.is_empty());
}
