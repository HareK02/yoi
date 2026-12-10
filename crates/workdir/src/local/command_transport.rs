//! Captured process bytes use a bounded queue, never the lossy Console channel.
//! Pipe backpressure bounds unread process output without temporary-file growth.
//! A replay page survives a lost HTTP response until its next cursor is sent.
//!
//! Unconfirmed cleanup or interrupted supervision deliberately retains execution resources and
//! memory reservations for the provider process lifetime, even after transport/session closure.
//! This is a fail-closed fence, not a cleanup owner that can retry or reclaim those resources.
//! There is no in-process recovery: operators must stop/verify potentially live execution units
//! before restarting the provider to reclaim reservations. Provider process death discards these
//! in-memory fences and does not itself prove that execution units stopped.

use super::*;
use crate::{CommandFailure, CommandFailureStage, CommandIoErrorKind, CommandOutputCollection};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::mpsc;

#[cfg(target_os = "linux")]
mod systemd;
#[cfg(not(target_os = "linux"))]
mod systemd {
    use super::*;
    pub(super) struct Scope;
    pub(super) async fn prepare(
        _: Option<u64>,
        _: &str,
        _: u64,
    ) -> std::io::Result<(Command, Scope)> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    impl Scope {
        pub(super) async fn finish(&mut self) -> crate::CommandResourceOutcome {
            crate::CommandResourceOutcome::SetupUnconfirmed {
                oom: crate::CommandOomObservation::Unknown,
                cleanup_confirmed: true,
            }
        }
    }
}

const QUEUE_CHUNKS: usize = 8;
pub(super) const MAX_COMMANDS: usize = 64;

#[derive(Debug)]
enum Message {
    Bytes(crate::CommandByteChunk),
}

#[derive(Debug)]
pub(super) struct LocalCommand {
    pub task: JoinHandle<()>,
    pub cancel: watch::Sender<bool>,
    pub status: watch::Receiver<Option<crate::CommandTerminal>>,
    pub transport: Arc<Mutex<Transport>>,
}

#[derive(Debug)]
pub(super) struct Transport {
    receiver: mpsc::Receiver<Message>,
    pending: Option<crate::CommandByteChunk>,
    cursor: u64,
    replay: Option<(u64, CommandOutput)>,
    terminal: Option<crate::CommandTerminal>,
    terminal_status: watch::Receiver<Option<crate::CommandTerminal>>,
}

impl Transport {
    pub async fn read(
        &mut self,
        request: &CommandOutputRequest,
    ) -> Result<CommandOutput, WorkdirError> {
        if !(1..=crate::MAX_COMMAND_READ_BYTES).contains(&request.limit) {
            return Err(WorkdirError::Conflict(
                "command byte limit is outside transport bounds".into(),
            ));
        }
        if let Some((cursor, page)) = &self.replay {
            if request.cursor == *cursor {
                if page
                    .chunks
                    .iter()
                    .map(|chunk| chunk.bytes.len())
                    .sum::<usize>()
                    > request.limit
                {
                    return Err(WorkdirError::Conflict(
                        "retry byte limit is smaller than retained page".into(),
                    ));
                }
                return Ok(page.clone());
            }
            if request.cursor != page.next_cursor {
                return Err(WorkdirError::Conflict(
                    "command cursor is not the current page acknowledgement".into(),
                ));
            }
            self.cursor = page.next_cursor;
            self.replay = None;
        }
        if request.cursor != self.cursor {
            return Err(WorkdirError::Conflict(
                "command cursor was acknowledged or is ahead of output".into(),
            ));
        }
        let mut page = CommandOutput {
            chunks: Vec::new(),
            next_cursor: self.cursor,
            terminal: self.terminal.clone(),
        };
        let mut remaining = request.limit;
        loop {
            let message = if let Some(chunk) = self.pending.take() {
                Some(Message::Bytes(chunk))
            } else if page.chunks.is_empty() && page.terminal.is_none() && request.wait {
                match tokio::time::timeout(crate::COMMAND_READ_WAIT, self.receiver.recv()).await {
                    Ok(message) => message,
                    Err(_) => break,
                }
            } else {
                match self.receiver.try_recv() {
                    Ok(message) => Some(message),
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => None,
                }
            };
            match message {
                Some(Message::Bytes(mut chunk)) => {
                    let count = remaining.min(chunk.bytes.len());
                    if count < chunk.bytes.len() {
                        let tail = chunk.bytes.split_off(count);
                        self.pending = Some(crate::CommandByteChunk {
                            sequence: chunk.sequence + count as u64,
                            stream: chunk.stream,
                            offset: chunk.offset + count as u64,
                            bytes: tail,
                        });
                    }
                    page.next_cursor += count as u64;
                    remaining -= count;
                    page.chunks.push(chunk);
                    if remaining == 0 {
                        break;
                    }
                }
                None if page.terminal.is_some() => break,
                None => {
                    let terminal = self.terminal_status.borrow().clone().ok_or_else(|| {
                        WorkdirError::Unavailable(
                            "command transport ended before terminal fence".into(),
                        )
                        .with_failure_reason(crate::WorkdirFailureReason::CommandTerminalMissing)
                    })?;
                    self.terminal = Some(terminal.clone());
                    page.terminal = Some(terminal);
                    break;
                }
            }
        }
        // An empty poll must not become a permanently replayed empty page.
        if !page.chunks.is_empty() || page.terminal.is_some() {
            self.replay = Some((self.cursor, page.clone()));
        }
        Ok(page)
    }

    pub fn terminal_delivered(&self) -> bool {
        self.replay
            .as_ref()
            .is_some_and(|(_, page)| page.terminal.is_some())
    }

    pub fn close(&mut self) {
        self.receiver.close();
    }
}

/// Retain resources until supervision completes without an unconfirmed-cleanup outcome.
/// Construct before spawning so even an unpolled task abort cannot drop active leases.
struct ExecutionResources {
    resources: Vec<Arc<dyn WorkdirSessionResource>>,
    cleanup_confirmed: bool,
}

impl Drop for ExecutionResources {
    fn drop(&mut self) {
        if !self.cleanup_confirmed {
            for resource in self.resources.drain(..) {
                std::mem::forget(resource);
            }
        }
    }
}

fn cleanup_unconfirmed(terminal: &crate::CommandTerminal) -> bool {
    matches!(
        terminal.resource_outcome,
        Some(
            crate::CommandResourceOutcome::Systemd {
                cleanup_confirmed: false,
                ..
            } | crate::CommandResourceOutcome::SetupUnconfirmed {
                cleanup_confirmed: false,
                ..
            }
        )
    )
}

struct MemoryReservation(Option<tokio::sync::OwnedSemaphorePermit>);

impl Drop for MemoryReservation {
    fn drop(&mut self) {
        if let Some(permit) = self.0.take() {
            permit.forget();
        }
    }
}

pub(super) fn start(
    cwd: PathBuf,
    request: CommandRequest,
    command_id: String,
    telemetry: CommandTelemetry,
    environment: BTreeMap<String, String>,
    resources: Vec<Arc<dyn WorkdirSessionResource>>,
    host: Arc<crate::CommandHost>,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> LocalCommand {
    let execution_id = command_id.clone();
    let execution_telemetry = telemetry.clone();
    let mut reservation = MemoryReservation(Some(permit));
    start_with(
        command_id,
        telemetry,
        resources,
        move |cancel, sender| async move {
            let terminal = execute(
                cwd,
                request,
                &execution_id,
                &execution_telemetry,
                environment,
                host,
                cancel,
                &sender,
            )
            .await;
            // Unknown cleanup must not release memory reservations for a unit
            // that may still execute. Fail closed until the operator intervenes.
            if !cleanup_unconfirmed(&terminal) {
                drop(reservation.0.take());
            }
            terminal
        },
    )
}

fn start_with<F: std::future::Future<Output = crate::CommandTerminal> + Send + 'static>(
    command_id: String,
    telemetry: CommandTelemetry,
    resources: Vec<Arc<dyn WorkdirSessionResource>>,
    execution: impl FnOnce(watch::Receiver<bool>, mpsc::Sender<Message>) -> F + Send + 'static,
) -> LocalCommand {
    let (sender, receiver) = mpsc::channel(QUEUE_CHUNKS);
    let (cancel, cancel_rx) = watch::channel(false);
    let (status_tx, status) = watch::channel(None);
    let transport = Arc::new(Mutex::new(Transport {
        receiver,
        pending: None,
        cursor: 0,
        replay: None,
        terminal: None,
        terminal_status: status.clone(),
    }));
    let resources = ExecutionResources {
        resources,
        cleanup_confirmed: false,
    };
    let task = tokio::spawn(async move {
        let mut resources = resources;
        let terminal = execution(cancel_rx, sender.clone()).await;
        resources.cleanup_confirmed = !cleanup_unconfirmed(&terminal);
        telemetry.terminal(&command_id, terminal.status, terminal.exit_code);
        // Closing the byte queue fences this already-published terminal, without
        // requiring spare queue capacity or a receiver to release task resources.
        let _ = status_tx.send(Some(terminal));
    });
    LocalCommand {
        task,
        cancel,
        status,
        transport,
    }
}

#[derive(Default)]
struct ByteAccounting {
    stdout: u64,
    stderr: u64,
    stdout_delivered: u64,
    stderr_delivered: u64,
}

impl ByteAccounting {
    fn terminal(
        &self,
        status: CommandStatus,
        exit_code: Option<i32>,
        process_failure: Option<CommandFailure>,
        output_collection: CommandOutputCollection,
    ) -> crate::CommandTerminal {
        crate::CommandTerminal {
            status,
            exit_code,
            process_failure,
            signal: None,
            resource_outcome: Some(crate::CommandResourceOutcome::Unconfined),
            output_collection,
            stdout_bytes: self.stdout,
            stderr_bytes: self.stderr,
            stdout_delivered_bytes: self.stdout_delivered,
            stderr_delivered_bytes: self.stderr_delivered,
            truncation_reason: (self.stdout > self.stdout_delivered
                || self.stderr > self.stderr_delivered)
                .then_some(crate::CommandOutputTruncation::ByteBudget),
        }
    }
}

async fn pump<R: AsyncRead + Unpin>(
    mut stdout: R,
    mut stderr: impl AsyncRead + Unpin,
    sender: &mpsc::Sender<Message>,
    telemetry: &CommandTelemetry,
    command_id: &str,
    mut remaining: u64,
    accounting: &mut ByteAccounting,
) -> Result<(), CommandFailure> {
    let mut stdout_done = false;
    let mut stderr_done = false;
    let mut stdout_decoder = CommandOutputDecoder::default();
    let mut stderr_decoder = CommandOutputDecoder::default();
    let mut sequence = 0;
    let mut stdout_buffer = [0; COMMAND_EVENT_CHUNK_BYTES];
    let mut stderr_buffer = [0; COMMAND_EVENT_CHUNK_BYTES];
    while !stdout_done || !stderr_done {
        // After quota, drain locally even if nobody acknowledges the queue.
        // Before quota, reserve first to retain bounded pipe backpressure.
        let permit = if remaining > 0 {
            let Ok(permit) = sender.reserve().await else {
                return Err(CommandFailure {
                    stage: CommandFailureStage::OutputDelivery,
                    reason: CommandIoErrorKind::Unknown,
                    os_code: None,
                });
            };
            Some(permit)
        } else {
            None
        };
        let (stream, result) = tokio::select! {
            result = stdout.read(&mut stdout_buffer), if !stdout_done => (CommandStream::Stdout, result),
            result = stderr.read(&mut stderr_buffer), if !stderr_done => (CommandStream::Stderr, result),
        };
        let buffer = match stream {
            CommandStream::Stdout => &stdout_buffer,
            CommandStream::Stderr => &stderr_buffer,
        };
        let count = result.map_err(|error| {
            CommandFailure::io(
                match stream {
                    CommandStream::Stdout => CommandFailureStage::StdoutRead,
                    CommandStream::Stderr => CommandFailureStage::StderrRead,
                },
                &error,
            )
        })?;
        let decoder = match stream {
            CommandStream::Stdout => &mut stdout_decoder,
            CommandStream::Stderr => &mut stderr_decoder,
        };
        if count == 0 {
            match stream {
                CommandStream::Stdout => stdout_done = true,
                CommandStream::Stderr => stderr_done = true,
            }
            publish_decoded_output(decoder, telemetry, command_id, stream, true);
            continue;
        }
        let (seen, delivered) = match stream {
            CommandStream::Stdout => (&mut accounting.stdout, &mut accounting.stdout_delivered),
            CommandStream::Stderr => (&mut accounting.stderr, &mut accounting.stderr_delivered),
        };
        *seen = seen.saturating_add(count as u64);
        let captured = remaining.min(count as u64) as usize;
        if captured > 0 {
            let offset = *delivered;
            decoder.read_offset += captured as u64;
            decoder.pending.extend_from_slice(&buffer[..captured]);
            publish_decoded_output(decoder, telemetry, command_id, stream, false);
            permit
                .expect("reserved while budget remains")
                .send(Message::Bytes(crate::CommandByteChunk {
                    sequence,
                    stream,
                    offset,
                    bytes: buffer[..captured].to_vec(),
                }));
            *delivered += captured as u64;
            sequence += captured as u64;
            remaining -= captured as u64;
        }
    }
    Ok(())
}

async fn execute(
    cwd: PathBuf,
    request: CommandRequest,
    command_id: &str,
    telemetry: &CommandTelemetry,
    environment: BTreeMap<String, String>,
    host: Arc<crate::CommandHost>,
    mut cancel: watch::Receiver<bool>,
    sender: &mpsc::Sender<Message>,
) -> crate::CommandTerminal {
    telemetry.started(command_id, request.tool_call_id);
    if *cancel.borrow() || cancel.has_changed().is_err() {
        return ByteAccounting::default().terminal(
            CommandStatus::Cancelled,
            None,
            None,
            CommandOutputCollection::NotStarted,
        );
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(request.timeout_secs);
    let (mut command, scope) = if host.isolated {
        let prepared = tokio::select! {
            result = systemd::prepare(host.memory_max, &request.command, request.timeout_secs) => result,
            _ = tokio::time::sleep_until(deadline) => {
                let mut terminal = ByteAccounting::default().terminal(CommandStatus::TimedOut, None, None, CommandOutputCollection::NotStarted);
                terminal.resource_outcome = Some(crate::CommandResourceOutcome::SetupUnconfirmed { oom: crate::CommandOomObservation::Unknown, cleanup_confirmed: true });
                return terminal;
            }
            _ = cancel.changed() => {
                let mut terminal = ByteAccounting::default().terminal(CommandStatus::Cancelled, None, None, CommandOutputCollection::NotStarted);
                terminal.resource_outcome = Some(crate::CommandResourceOutcome::SetupUnconfirmed { oom: crate::CommandOomObservation::Unknown, cleanup_confirmed: true });
                return terminal;
            }
        };
        match prepared {
            Ok((command, scope)) => (command, Some(scope)),
            Err(error) => {
                let mut terminal = ByteAccounting::default().terminal(
                    CommandStatus::Failed,
                    None,
                    Some(CommandFailure::io(CommandFailureStage::Spawn, &error)),
                    CommandOutputCollection::NotStarted,
                );
                terminal.resource_outcome = Some(crate::CommandResourceOutcome::SetupUnconfirmed {
                    oom: crate::CommandOomObservation::Unknown,
                    cleanup_confirmed: true,
                });
                return terminal;
            }
        }
    } else {
        let mut command = Command::new("bash");
        command.arg("-c").arg(&request.command);
        (command, None)
    };
    command
        .current_dir(cwd)
        .envs(environment)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.as_std_mut().process_group(0);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let mut terminal = ByteAccounting::default().terminal(
                CommandStatus::Failed,
                None,
                Some(CommandFailure::io(CommandFailureStage::Spawn, &error)),
                CommandOutputCollection::NotStarted,
            );
            if host.isolated {
                terminal.resource_outcome = Some(crate::CommandResourceOutcome::SetupUnconfirmed {
                    oom: crate::CommandOomObservation::Unknown,
                    cleanup_confirmed: true,
                });
            }
            return terminal;
        }
    };
    drop(command);
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    supervise_with_scope(
        child,
        stdout,
        stderr,
        deadline,
        request.transport_byte_budget,
        command_id,
        telemetry,
        cancel,
        sender,
        scope,
    )
    .await
}

// Substitute only syscalls and readers: injected faults run the production supervisor.
trait CommandProcess: Send {
    fn id(&self) -> Option<u32>;
    fn start_kill(&mut self);
    fn wait(
        &mut self,
    ) -> impl std::future::Future<Output = std::io::Result<std::process::ExitStatus>> + Send;
}

impl CommandProcess for tokio::process::Child {
    fn id(&self) -> Option<u32> {
        self.id()
    }
    fn start_kill(&mut self) {
        let _ = self.start_kill();
    }
    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.wait().await
    }
}

fn process_result(
    result: std::io::Result<std::process::ExitStatus>,
) -> (
    CommandStatus,
    Option<i32>,
    Option<CommandFailure>,
    Option<i32>,
) {
    match result {
        Ok(exit) => (
            if exit.success() {
                CommandStatus::Completed
            } else {
                CommandStatus::Failed
            },
            exit.code(),
            None,
            {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    exit.signal()
                }
                #[cfg(not(unix))]
                {
                    None
                }
            },
        ),
        Err(error) => (
            CommandStatus::Failed,
            None,
            Some(CommandFailure::io(CommandFailureStage::Wait, &error)),
            None,
        ),
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn supervise(
    child: impl CommandProcess,
    stdout: impl AsyncRead + Unpin,
    stderr: impl AsyncRead + Unpin,
    timeout_secs: u64,
    byte_budget: u64,
    command_id: &str,
    telemetry: &CommandTelemetry,
    cancel: watch::Receiver<bool>,
    sender: &mpsc::Sender<Message>,
) -> crate::CommandTerminal {
    supervise_with_scope(
        child,
        stdout,
        stderr,
        tokio::time::Instant::now() + Duration::from_secs(timeout_secs),
        byte_budget,
        command_id,
        telemetry,
        cancel,
        sender,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn supervise_with_scope(
    mut child: impl CommandProcess,
    stdout: impl AsyncRead + Unpin,
    stderr: impl AsyncRead + Unpin,
    deadline: tokio::time::Instant,
    byte_budget: u64,
    command_id: &str,
    telemetry: &CommandTelemetry,
    mut cancel: watch::Receiver<bool>,
    sender: &mpsc::Sender<Message>,
    mut scope: Option<systemd::Scope>,
) -> crate::CommandTerminal {
    let mut process_group = CommandProcessGroupGuard::new(child.id());
    let mut accounting = ByteAccounting::default();
    let (mut status, exit_code, process_failure, signal, output_collection, resource_outcome) = {
        let output = pump(
            stdout,
            stderr,
            sender,
            telemetry,
            command_id,
            byte_budget,
            &mut accounting,
        );
        tokio::pin!(output);
        let mut collected = None;
        let timeout = tokio::time::sleep_until(deadline);
        tokio::pin!(timeout);
        let terminal = loop {
            tokio::select! {
                result = &mut output, if collected.is_none() => {
                    let failed = result.is_err();
                    collected = Some(result);
                    if failed {
                        process_group.terminate();
                        child.start_kill();
                        break process_result(child.wait().await);
                    }
                }
                exit = child.wait() => {
                    process_group.terminate();
                    break process_result(exit);
                }
                _ = &mut timeout => {
                    process_group.terminate();
                    child.start_kill();
                    let (_, code, failure, signal) = process_result(child.wait().await);
                    break (CommandStatus::TimedOut, code, failure, signal);
                }
                _ = sender.closed() => {
                    process_group.terminate();
                    child.start_kill();
                    let (_, code, failure, signal) = process_result(child.wait().await);
                    break (CommandStatus::Cancelled, code, failure, signal);
                }
                changed = cancel.changed() => {
                    if changed.is_err() || *cancel.borrow() {
                        process_group.terminate();
                        child.start_kill();
                        let (_, code, failure, signal) = process_result(child.wait().await);
                        break (CommandStatus::Cancelled, code, failure, signal);
                    }
                }
            }
        };
        // Reap the launcher before stopping its exact unit: an in-flight scope
        // start cannot race a premature stop and then launch a detached command.
        let resources = match scope.as_mut() {
            Some(scope) => scope.finish().await,
            None => crate::CommandResourceOutcome::Unconfined,
        };
        // Exit is not pipe EOF. Retain read failures first observed during drain.
        let result = match collected {
            Some(result) => result,
            None => {
                // Neither a backpressured consumer nor inherited pipes held by
                // an escaped unconfined descendant may keep this owner forever.
                // Healthy completed commands can drain until their original
                // deadline; cancellation/timeout and uncertain unit cleanup get
                // only a bounded final drain. Never report incomplete drain as EOF.
                let grace = Duration::from_secs(3);
                let now = tokio::time::Instant::now();
                let drain_deadline = if matches!(
                    terminal.0,
                    CommandStatus::Cancelled | CommandStatus::TimedOut
                ) || matches!(
                    resources,
                    crate::CommandResourceOutcome::SetupUnconfirmed { .. }
                        | crate::CommandResourceOutcome::Systemd {
                            cleanup_confirmed: false,
                            ..
                        }
                ) {
                    now + grace
                } else {
                    deadline.max(now) + grace
                };
                let result = tokio::time::timeout_at(drain_deadline, &mut output)
                    .await
                    .unwrap_or(Err(CommandFailure {
                        stage: CommandFailureStage::OutputDrain,
                        reason: CommandIoErrorKind::TimedOut,
                        os_code: None,
                    }));
                result.map_err(|mut failure| {
                    failure.stage = match failure.stage {
                        CommandFailureStage::StdoutRead => CommandFailureStage::StdoutDrain,
                        CommandFailureStage::StderrRead => CommandFailureStage::StderrDrain,
                        stage => stage,
                    };
                    failure
                })
            }
        };
        let collection = match result {
            Ok(()) => CommandOutputCollection::Complete,
            Err(failure) => CommandOutputCollection::Incomplete { failure },
        };
        (
            terminal.0, terminal.1, terminal.2, terminal.3, collection, resources,
        )
    };
    if status == CommandStatus::Completed
        && matches!(
            resource_outcome,
            crate::CommandResourceOutcome::SetupUnconfirmed { .. }
                | crate::CommandResourceOutcome::Systemd {
                    oom: crate::CommandOomObservation::SystemdOomKill,
                    ..
                }
                | crate::CommandResourceOutcome::Systemd {
                    cleanup_confirmed: false,
                    ..
                }
        )
    {
        status = CommandStatus::Failed;
    }
    let mut terminal = accounting.terminal(status, exit_code, process_failure, output_collection);
    terminal.signal = signal;
    terminal.resource_outcome = Some(resource_outcome);
    terminal
}

#[cfg(test)]
mod tests;
