//! Manages connection-specific Console loops and client-local attachment staging.
//!
//! Staging uses Backend transport; completion replaces the corresponding input chip
//! with an UploadedFile reference. Connections own only unsent resources. Deleting
//! drafts does not remove accepted, restored, or historical attachments. Standalone
//! has no upload API, so it retains typed drafts and reports the unsupported operation
//! rather than falling back to sending raw paths.

mod internal_worker;

use internal_worker::{Delivery as InternalWorkerDelivery, SelectedWorkerSubscription};

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::Duration;

use crossterm::event::{
    self, DisableMouseCapture, Event as TermEvent, KeyCode, KeyEvent, KeyModifiers,
    KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{Command, execute};
use protocol::{Event, Method, Segment, UploadedFileRef, WorkerStatus};
#[cfg(feature = "e2e-test")]
use protocol::{Greeting, RewindSummary};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use standalone::{StandaloneHost, StandaloneLaunchConfig};
use tokio::sync::mpsc;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use client::transport::Socket;
use client::{BackendRuntimeTarget, Client, StandaloneWorkerResumeIntent, connect_backend_runtime};

use crate::app::{ActionbarNoticeLevel, ActionbarNoticeSource, App};
use crate::composer_keys::{ComposerEditAction, composer_edit_action};
use crate::ui;

pub(crate) type ConsoleTerminal = Terminal<CrosstermBackend<io::Stdout>>;

/// Enable SGR coordinates plus normal mouse tracking. This captures clicks,
/// releases, and wheel events without drag-capture modes (`?1002h`/`?1003h`)
/// so terminal-native drag selection remains available during startup.
#[derive(Debug, Clone, Copy)]
struct EnableSinglePodMouseCapture;

impl Command for EnableSinglePodMouseCapture {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        // 1006: SGR extended coordinates used by crossterm's parser
        // 1000: normal mouse tracking (button presses/releases and wheel)
        f.write_str("\x1B[?1006h\x1B[?1000h")
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> io::Result<()> {
        Ok(())
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        true
    }
}

/// Enable Dashboard mouse input without drag tracking. The Dashboard only needs
/// button presses/releases and wheel events; enabling `?1002h` can make terminal
/// drag selection look captured and is intentionally avoided before startup.
#[derive(Debug, Clone, Copy)]
struct EnableDashboardMouseCapture;

impl Command for EnableDashboardMouseCapture {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        // 1006: SGR extended coordinates used by crossterm's parser
        // 1000: normal mouse tracking (button presses/releases and wheel)
        f.write_str("\x1B[?1006h\x1B[?1000h")
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> io::Result<()> {
        Ok(())
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        true
    }
}

fn copy_to_terminal_clipboard<W: io::Write>(out: &mut W, text: &str) -> io::Result<()> {
    let encoded = BASE64_STANDARD.encode(text.as_bytes());
    write!(out, "\x1B]52;c;{}\x07", encoded)?;
    out.flush()
}

fn copy_selection_to_writer<W: io::Write>(app: &mut App, out: &mut W) -> bool {
    let Some(text) = app.selected_worker_view_mut().text_selection.copy_text() else {
        return false;
    };

    let result = copy_to_terminal_clipboard(out, &text);
    app.selected_worker_view_mut().text_selection.clear();
    match result {
        Ok(()) => {
            app.flash_actionbar_notice(
                "Copied selected text to terminal clipboard.",
                ActionbarNoticeLevel::Info,
                ActionbarNoticeSource::Tui,
                Duration::from_secs(3),
            );
        }
        Err(_) => {
            app.flash_actionbar_notice(
                "Copy failed: terminal clipboard write failed.",
                ActionbarNoticeLevel::Error,
                ActionbarNoticeSource::Tui,
                Duration::from_secs(5),
            );
        }
    }
    true
}

fn copy_selection_to_terminal(app: &mut App) -> bool {
    let mut stdout = io::stdout();
    copy_selection_to_writer(app, &mut stdout)
}

struct AttachmentUploadResult {
    id: String,
    result: Result<UploadedFileRef, String>,
}
struct StagedUpload {
    path: PathBuf,
    task: Option<tokio::task::JoinHandle<()>>,
    reference: Option<UploadedFileRef>,
}
struct ConsoleConnection<T> {
    client: Client<T>,
    standalone_host: Option<StandaloneHost>,
    backend_target: Option<BackendRuntimeTarget>,
    staged_uploads: HashMap<String, StagedUpload>,
    typed_submissions: HashMap<String, Method>,
    active_uploads: usize,
    internal_worker: Option<SelectedWorkerSubscription>,
    poll_internal_worker_first: bool,
}

async fn upload_client_path(
    target: &BackendRuntimeTarget,
    path: &Path,
    upload_id: &str,
) -> Result<UploadedFileRef, Box<dyn std::error::Error>> {
    let metadata = tokio::fs::metadata(path).await?;
    if !metadata.is_file() {
        return Err(
            io::Error::new(io::ErrorKind::InvalidInput, "attachment path is not a file").into(),
        );
    }
    if metadata.len() > 10 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "attachment exceeds the 10 MiB limit",
        )
        .into());
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "attachment file name is not valid UTF-8",
            )
        })?;
    let media_type = attachment_media_type(path).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "attachment file type is not supported",
        )
    })?;
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    tokio::fs::File::open(path)
        .await?
        .take(10 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > 10 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "attachment exceeds the 10 MiB limit",
        )
        .into());
    }
    target
        .upload_file_with_id(upload_id, file_name, media_type, bytes)
        .await
        .map_err(Into::into)
}

fn attachment_media_type(path: &Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|extension| extension.to_str())?
        .to_ascii_lowercase()
        .as_str()
    {
        "txt" | "log" | "rs" | "toml" | "yaml" | "yml" | "dcdl" | "csv" => Some("text/plain"),
        "md" => Some("text/markdown"),
        "json" => Some("application/json"),
        "pdf" => Some("application/pdf"),
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

impl<T: Socket> ConsoleConnection<T> {
    fn with_standalone_host(client: Client<T>, host: StandaloneHost) -> Self {
        Self {
            client,
            standalone_host: Some(host),
            backend_target: None,
            staged_uploads: HashMap::new(),
            typed_submissions: HashMap::new(),
            active_uploads: 0,
            internal_worker: None,
            poll_internal_worker_first: false,
        }
    }

    fn with_backend_target(client: Client<T>, target: BackendRuntimeTarget) -> Self {
        Self {
            client,
            standalone_host: None,
            backend_target: Some(target),
            staged_uploads: HashMap::new(),
            typed_submissions: HashMap::new(),
            active_uploads: 0,
            internal_worker: None,
            poll_internal_worker_first: false,
        }
    }

    fn sync_internal_worker(&mut self, app: &mut App) {
        app.reconcile_internal_worker_selection();
        let selected = app.selected_internal_worker_session_id().map(str::to_owned);
        if self
            .internal_worker
            .as_ref()
            .map(|stream| stream.session_id.as_str())
            == selected.as_deref()
        {
            return;
        }
        // Drop before opening the replacement: stale buffered events cannot
        // cross the selection boundary, including child A -> B -> A.
        if let Some(old) = self.internal_worker.take() {
            app.end_internal_worker_subscription(&old.session_id);
        }
        let Some(session_id) = selected else {
            return;
        };
        app.begin_internal_worker_subscription(&session_id);
        self.internal_worker = Some(if let Some(host) = &self.standalone_host {
            let client = host.connect_internal_worker(&session_id);
            SelectedWorkerSubscription::connect(session_id, async move { client })
        } else if let Some(target) = self.backend_target.clone() {
            let selected_id = session_id.clone();
            SelectedWorkerSubscription::connect(session_id, async move {
                client::connect_backend_internal_worker(target, &selected_id)
                    .await
                    .map_err(|error| error.to_string())
            })
        } else {
            app.fail_internal_worker_subscription(
                &session_id,
                "no child subscription transport".into(),
            );
            return;
        });
    }

    fn try_next_console_event(
        &mut self,
    ) -> Result<Option<ConsoleEvent>, Box<dyn std::error::Error>> {
        // Alternate preference so a noisy child cannot starve parent discovery,
        // receipts or control state (and a busy parent cannot starve the child).
        self.poll_internal_worker_first = !self.poll_internal_worker_first;
        if !self.poll_internal_worker_first {
            if let Some(event) = self.client.try_next_event()? {
                return Ok(Some(ConsoleEvent::Parent(Some(event))));
            }
        }
        if let Some(stream) = &mut self.internal_worker {
            if let Some(delivery) = stream.try_next() {
                return Ok(Some(ConsoleEvent::InternalWorker {
                    session_id: stream.session_id.clone(),
                    delivery,
                }));
            }
        }
        Ok(self
            .client
            .try_next_event()?
            .map(|event| ConsoleEvent::Parent(Some(event))))
    }

    async fn next_console_event(&mut self) -> Result<ConsoleEvent, Box<dyn std::error::Error>> {
        tokio::select! {
            event = self.client.next_event() => Ok(ConsoleEvent::Parent(event?)),
            delivery = async {
                match &mut self.internal_worker {
                    Some(stream) => (stream.session_id.clone(), stream.next().await),
                    None => std::future::pending().await,
                }
            } => Ok(ConsoleEvent::InternalWorker { session_id: delivery.0, delivery: delivery.1 }),
        }
    }

    async fn send(&mut self, method: &Method) -> Result<(), Box<dyn std::error::Error>> {
        // A failed write may still have delivered a complete request. Track ownership
        // before transport I/O and fence deletion until authoritative admission.
        if let Method::Submit {
            submission_request_id,
            input,
        } = method
        {
            if input.iter().any(|segment| {
                matches!(
                    segment,
                    Segment::UploadedFile { .. } | Segment::FeatureInvoke { .. }
                )
            }) {
                self.typed_submissions
                    .insert(submission_request_id.clone(), method.clone());
            }
        }
        self.client.send(method).await?;
        Ok(())
    }
    fn start_upload(
        &mut self,
        path: PathBuf,
        id: String,
        result_tx: mpsc::UnboundedSender<AttachmentUploadResult>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let target = self.backend_target.clone().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "client-local file upload is available only for Backend Workers",
            )
        })?;
        if self
            .staged_uploads
            .get(&id)
            .is_some_and(|upload| upload.task.is_some())
        {
            return Ok(());
        }
        self.active_uploads += 1;
        let upload_id = id.clone();
        let upload_path = path.clone();
        let task = tokio::spawn(async move {
            let result = upload_client_path(&target, &upload_path, &upload_id)
                .await
                .map_err(|error| error.to_string());
            let _ = result_tx.send(AttachmentUploadResult {
                id: upload_id,
                result,
            });
        });
        self.staged_uploads.insert(
            id,
            StagedUpload {
                path,
                task: Some(task),
                reference: None,
            },
        );
        Ok(())
    }
    fn has_active_uploads(&self) -> bool {
        self.active_uploads != 0
    }
    fn observe_worker_event(&mut self, event: &Event) -> bool {
        match event {
            Event::SubmissionAccepted {
                submission_request_id,
                ..
            } => {
                if let Some(Method::Submit { input, .. }) =
                    self.typed_submissions.remove(submission_request_id)
                {
                    self.release_accepted_attachments(&input);
                    return true;
                }
            }
            Event::SubmissionRejected {
                submission_request_id,
                ..
            } => {
                self.typed_submissions.remove(submission_request_id);
            }
            Event::UserMessage { segments, .. } => {
                self.release_accepted_attachments(segments);
                self.typed_submissions.retain(|_, method| !matches!(method, Method::Submit { input, .. } if input == segments));
            }
            _ => {}
        }
        false
    }
    fn release_accepted_attachments(&mut self, segments: &[Segment]) {
        let ids = segments
            .iter()
            .filter_map(|segment| match segment {
                Segment::UploadedFile { file } => Some(file.artifact_id.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        self.staged_uploads.retain(|_, upload| {
            !upload
                .reference
                .as_ref()
                .is_some_and(|reference| ids.contains(&reference.artifact_id.as_str()))
        });
    }
    fn attachment_is_submitting(&self, artifact_id: &str) -> bool {
        self.typed_submissions.values().any(|method| matches!(method, Method::Submit { input, .. }
            if input.iter().any(|segment| matches!(segment, Segment::UploadedFile { file } if file.artifact_id == artifact_id))))
    }
    async fn delete_draft_attachment(&mut self, reference: &UploadedFileRef) {
        if self.attachment_is_submitting(&reference.artifact_id) {
            return;
        }
        let id = self.staged_uploads.iter().find_map(|(id, upload)| {
            upload
                .reference
                .as_ref()
                .filter(|owned| owned.artifact_id == reference.artifact_id)
                .map(|_| id.clone())
        });
        // History/accepted/restored files are not this connection's unsent staging.
        if let Some(id) = id {
            self.cancel_stage(&id).await;
        }
    }
    async fn cancel_stage(&mut self, id: &str) {
        let Some(upload) = self.staged_uploads.remove(id) else {
            return;
        };
        if let Some(task) = upload.task {
            self.active_uploads = self.active_uploads.saturating_sub(1);
            task.abort();
        }
        if let Some(target) = &self.backend_target {
            let _ = target.cancel_file_upload(id).await;
            if let Some(reference) = upload.reference {
                let _ = target.delete_uploaded_file(&reference.artifact_id).await;
            }
        }
    }
    async fn finish_upload(&mut self, app: &mut App, result: AttachmentUploadResult) {
        let Some(upload) = self.staged_uploads.get_mut(&result.id) else {
            if let (Some(target), Ok(reference)) = (&self.backend_target, result.result) {
                if reference.source_entry_id.is_none() {
                    let _ = target.delete_uploaded_file(&reference.artifact_id).await;
                }
            }
            return;
        };
        if upload.task.take().is_some() {
            self.active_uploads = self.active_uploads.saturating_sub(1);
        }
        match result.result {
            Ok(reference) => {
                if reference.source_entry_id.is_some() {
                    // An idempotent retry may return an already committed resource.
                    self.staged_uploads.remove(&result.id);
                    app.input
                        .finish_attachment_stage(&result.id, Some(reference));
                    return;
                }
                upload.reference = Some(reference.clone());
                if !app
                    .input
                    .finish_attachment_stage(&result.id, Some(reference))
                {
                    self.cancel_stage(&result.id).await;
                } else {
                    app.completion = None;
                    app.clear_actionbar_notice();
                }
            }
            Err(error) => {
                if !app.input.finish_attachment_stage(&result.id, None) {
                    self.cancel_stage(&result.id).await;
                } else {
                    app.push_error(format!(
                        "Attachment upload failed: {error}. Alt+Enter on the failed chip retries."
                    ));
                }
            }
        }
    }
    async fn shutdown(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.internal_worker = None;
        let ids =
            self.staged_uploads
                .iter()
                .filter(|(_, upload)| {
                    !upload.reference.as_ref().is_some_and(|reference| {
                        self.attachment_is_submitting(&reference.artifact_id)
                    })
                })
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
        for id in ids {
            self.cancel_stage(&id).await;
        }
        // Disconnect leaves in-flight acceptance ambiguous; never delete those resources.
        if let Some(host) = self.standalone_host.take() {
            host.shutdown().await?;
        }
        Ok(())
    }
}

pub(crate) async fn run_standalone(
    workspace_root: PathBuf,
    state_dir: PathBuf,
    worker_name: Option<String>,
    profile: Option<String>,
    subject_id: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let worker_name = worker_name.unwrap_or_else(|| "local".to_string());
    let profile = profile.map_or(manifest::ProfileSelector::Default, |profile| {
        manifest::ProfileSelector::parse_cli(&profile)
    });
    let history_root = workspace_root.clone();
    let launch =
        StandaloneLaunchConfig::new(workspace_root, state_dir, profile, worker_name.clone());
    let launch = if let Some(subject_id) = subject_id {
        launch.with_subject(subject_id)
    } else {
        launch
    };
    let launch = launch.resolve().map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Standalone launch configuration failed: {error}"),
        )
    })?;
    let host = StandaloneHost::start(launch)
        .await
        .map_err(|error| io::Error::other(format!("Standalone Worker startup failed: {error}")))?;
    run_standalone_host(host, worker_name, history_root).await
}

pub(crate) async fn run_standalone_restore(
    intent: StandaloneWorkerResumeIntent,
) -> Result<(), Box<dyn std::error::Error>> {
    let worker_id = intent.worker_id.parse().map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Invalid standalone Worker ID: {error}"),
        )
    })?;
    let host = StandaloneHost::restore(intent.state_dir, worker_id)
        .await
        .map_err(|error| io::Error::other(format!("Standalone restore failed: {error}")))?;
    let worker_label = host.record().worker_name.clone();
    let history_root = host.record().cwd.canonical_path.clone();
    run_standalone_host(host, worker_label, history_root).await
}

fn standalone_console_app(worker_label: String, history_root: &Path) -> App {
    let mut app = App::new_with_persistent_input_history(worker_label, history_root);
    app.connected = true;
    app
}

async fn run_standalone_host(
    host: StandaloneHost,
    worker_label: String,
    history_root: PathBuf,
) -> Result<(), Box<dyn std::error::Error>> {
    let client = host.connect();
    let mut connection = ConsoleConnection::with_standalone_host(client, host);

    let mut terminal = match enter_fullscreen() {
        Ok(terminal) => terminal,
        Err(error) => {
            let _ = connection.shutdown().await;
            return Err(error);
        }
    };
    let mut app = standalone_console_app(worker_label, &history_root);
    let run_result = run_loop(&mut terminal, &mut app, &mut connection).await;
    let shutdown_result = connection
        .shutdown()
        .await
        .map_err(|error| io::Error::other(format!("Standalone Worker shutdown failed: {error}")));
    let leave_result = leave_fullscreen(&mut terminal);

    if let Err(error) = run_result {
        return Err(error);
    }
    shutdown_result?;
    leave_result?;
    Ok(())
}

pub(crate) async fn run_backend_runtime(
    target: BackendRuntimeTarget,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(snapshot) = target.initial_snapshot.clone() {
        let client = Client::new(RetainedSnapshotSocket::new(snapshot)?);
        return run_backend_console(target, client, false, None).await;
    }
    let client = connect_backend_runtime(target.clone()).await?;
    run_backend_console(target, client, true, None).await
}

pub(crate) enum CreatedWorkerConsoleError {
    Connection,
    AfterOpening,
}

pub(crate) async fn run_created_worker(
    target: BackendRuntimeTarget,
) -> Result<(), CreatedWorkerConsoleError> {
    let mut client = connect_backend_runtime(target.clone())
        .await
        .map_err(|_| CreatedWorkerConsoleError::Connection)?;
    let opening = created_worker_opening(&mut client)
        .await
        .map_err(|_| CreatedWorkerConsoleError::Connection)?;
    run_backend_console(target, client, true, Some(opening))
        .await
        .map_err(|_| CreatedWorkerConsoleError::AfterOpening)
}

// The Backend upgrades WS before connecting the Worker. Until the protocol
// opens, even a well-formed Error can be a private connection diagnostic, not
// a Worker alert. Do not draw the target or accept input during this interval.
pub(super) async fn created_worker_opening<T: Socket>(client: &mut Client<T>) -> io::Result<Event> {
    match tokio::time::timeout(Duration::from_secs(30), client.next_event()).await {
        Ok(Ok(Some(event @ (Event::Snapshot { .. } | Event::Greeting { .. })))) => Ok(event),
        _ => Err(io::Error::other("Worker protocol did not open")),
    }
}

async fn run_backend_console<T: Socket>(
    target: BackendRuntimeTarget,
    client: Client<T>,
    connected: bool,
    opening: Option<Event>,
) -> Result<(), Box<dyn std::error::Error>> {
    let worker_label = match target.initial_notice.as_deref() {
        Some(notice) => format!("{} — {notice}", target.display_label()),
        None => target.display_label(),
    };
    let workspace_root = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let mut app = App::new_with_persistent_input_history(worker_label, &workspace_root);
    app.set_completion_target(
        serde_json::to_string(&(
            &target.base_url,
            &target.workspace_id,
            &target.runtime_id,
            &target.worker_id,
        ))
        .expect("serializing a Backend target cannot fail"),
    );
    app.connected = connected;
    let mut connection = ConsoleConnection::with_backend_target(client, target);
    if let Some(event) = opening {
        handle_console_event(&mut app, &mut connection, ConsoleEvent::Parent(Some(event))).await?;
    }
    let mut terminal = enter_fullscreen()?;
    let result = run_loop(&mut terminal, &mut app, &mut connection).await;
    let _ = leave_fullscreen(&mut terminal);
    result
}

struct RetainedSnapshotSocket {
    event: Option<String>,
}

impl RetainedSnapshotSocket {
    fn new(snapshot: protocol::SessionSnapshot) -> Result<Self, serde_json::Error> {
        Ok(Self {
            event: Some(serde_json::to_string(&Event::Snapshot {
                session: snapshot,
                greeting: protocol::Greeting {
                    worker_name: "retained worker".to_string(),
                    cwd: String::new(),
                    provider: "retained session".to_string(),
                    model: String::new(),
                    reasoning: None,
                    scope_summary: "read-only retained session".to_string(),
                    tools: Vec::new(),
                    context_window: 0,
                    context_tokens: 0,
                    context_usage: None,
                },
                state: protocol::WorkerStateSnapshot::initial(),
                in_flight: protocol::InFlightSnapshot::default(),
                sub_worker_restore_diagnostics: Vec::new(),
                internal_workers: Vec::new(),
            })?),
        })
    }
}

#[async_trait::async_trait]
impl Socket for RetainedSnapshotSocket {
    type Error = std::convert::Infallible;

    async fn send(&mut self, _message: String) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn next(&mut self) -> Result<Option<String>, Self::Error> {
        if self.event.is_some() {
            return Ok(self.event.take());
        }
        std::future::pending::<Result<Option<String>, Self::Error>>().await
    }

    fn try_next(&mut self) -> Result<Option<String>, Self::Error> {
        Ok(self.event.take())
    }
}

fn enter_fullscreen() -> Result<ConsoleTerminal, Box<dyn std::error::Error>> {
    let mut stdout = io::stdout();
    // Enable button-event tracking so the transcript can own drag selection;
    // avoid all-motion capture because hover-motion reports are unnecessary.
    // Legacy terminals collapse modified Enter into Enter. Request disambiguation
    // on supporting terminals; unsupported terminals ignore this protocol.
    execute!(
        stdout,
        EnterAlternateScreen,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES),
        EnableSinglePodMouseCapture
    )?;
    let backend = CrosstermBackend::new(stdout);
    Ok(Terminal::new(backend)?)
}

pub(crate) fn enter_dashboard_fullscreen() -> Result<ConsoleTerminal, Box<dyn std::error::Error>> {
    let mut stdout = io::stdout();
    // Dashboard needs clicks and wheel input only; do not capture drag motion before
    // the first visible frame.
    execute!(
        stdout,
        EnterAlternateScreen,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES),
        EnableDashboardMouseCapture
    )?;
    let backend = CrosstermBackend::new(stdout);
    Ok(Terminal::new(backend)?)
}

fn leave_fullscreen(terminal: &mut ConsoleTerminal) -> io::Result<()> {
    execute!(
        terminal.backend_mut(),
        DisableMouseCapture,
        PopKeyboardEnhancementFlags,
        LeaveAlternateScreen
    )
}

pub(crate) fn leave_dashboard_fullscreen(terminal: &mut ConsoleTerminal) -> io::Result<()> {
    leave_fullscreen(terminal)
}

type TerminalEventResult = io::Result<TermEvent>;

const TERMINAL_POLL_INTERVAL: Duration = Duration::from_millis(50);
const TERMINAL_EVENT_DRAIN_LIMIT: usize = 64;
const POD_EVENT_DRAIN_LIMIT: usize = 32;

struct TerminalEventReader {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl TerminalEventReader {
    fn spawn() -> io::Result<(Self, mpsc::UnboundedReceiver<TerminalEventResult>)> {
        let (tx, rx) = mpsc::unbounded_channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("yoi-tui-terminal-reader".to_string())
            .spawn(move || read_terminal_events(thread_stop, tx))?;

        Ok((
            Self {
                stop,
                thread: Some(thread),
            },
            rx,
        ))
    }
}

impl Drop for TerminalEventReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn read_terminal_events(stop: Arc<AtomicBool>, tx: mpsc::UnboundedSender<TerminalEventResult>) {
    while !stop.load(Ordering::Relaxed) {
        match event::poll(TERMINAL_POLL_INTERVAL) {
            Ok(false) => {}
            Ok(true) => {
                let event = event::read();
                let should_stop = event.is_err();
                if tx.send(event).is_err() || should_stop {
                    break;
                }
            }
            Err(e) => {
                let _ = tx.send(Err(e));
                break;
            }
        }
    }
}

#[cfg(feature = "e2e-test")]
pub(crate) async fn run_e2e_rewind(worker_name: String) -> Result<(), Box<dyn std::error::Error>> {
    let mut terminal = enter_fullscreen()?;
    let result = run_e2e_rewind_fixture(&mut terminal, worker_name).await;
    let leave_result = leave_fullscreen(&mut terminal);
    result?;
    leave_result?;
    Ok(())
}

#[cfg(feature = "e2e-test")]
async fn run_e2e_rewind_fixture(
    terminal: &mut ConsoleTerminal,
    worker_name: String,
) -> Result<(), Box<dyn std::error::Error>> {
    let workspace_root = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let mut app = App::new_with_persistent_input_history(worker_name.clone(), &workspace_root);
    app.connected = true;
    app.handle_worker_event(Event::Snapshot {
        session: protocol::SessionSnapshot {
            pending_submissions: protocol::PendingSubmissionsSnapshot::default(),
            entries: Vec::new(),
        },
        state: WorkerStatus::Idle.into(),
        in_flight: protocol::InFlightSnapshot::default(),
        sub_worker_restore_diagnostics: Vec::new(),
        internal_workers: Vec::new(),
        greeting: Greeting {
            worker_name: worker_name.clone(),
            cwd: workspace_root.display().to_string(),
            provider: "e2e-fixture".to_string(),
            model: "canned".to_string(),
            reasoning: None,
            scope_summary: "isolated e2e rewind fixture".to_string(),
            tools: Vec::new(),
            context_window: 0,
            context_tokens: 0,
            context_usage: None,
        },
    });

    let (_reader, mut term_rx) = TerminalEventReader::spawn()?;
    app.handle_worker_event(Event::UserMessage {
        entry_id: Some("rewind-fixture-input".into()),
        segments: vec![Segment::text("candidate rewind target")],
    });
    let mut rewind_submit_count = 0usize;
    let mut pending_apply: Option<std::time::Instant> = None;
    let apply_delay = Duration::from_millis(400);
    #[cfg(feature = "e2e-test")]
    crate::e2e_observer::emit(
        "single_worker",
        "rewind_fixture_ready",
        serde_json::json!({ "worker": worker_name.clone() }),
    );
    terminal.draw(|frame| ui::draw(frame, &mut app))?;

    loop {
        let wait = pending_apply.map(|submitted_at| {
            apply_delay
                .checked_sub(submitted_at.elapsed())
                .unwrap_or(Duration::ZERO)
        });
        let input = match wait {
            Some(Duration::ZERO) => E2eRewindInput::Tick,
            Some(timeout) => match tokio::time::timeout(timeout, term_rx.recv()).await {
                Ok(Some(Ok(event))) => E2eRewindInput::Terminal(event),
                Ok(Some(Err(err))) => return Err(Box::new(err)),
                Ok(None) => E2eRewindInput::TerminalClosed,
                Err(_) => E2eRewindInput::Tick,
            },
            None => match term_rx.recv().await {
                Some(Ok(event)) => E2eRewindInput::Terminal(event),
                Some(Err(err)) => return Err(Box::new(err)),
                None => E2eRewindInput::TerminalClosed,
            },
        };

        let mut needs_draw = false;
        match input {
            E2eRewindInput::Terminal(TermEvent::Key(key)) => {
                let duplicate_enter_pending = matches!(key.code, KeyCode::Enter)
                    && app
                        .rewind_picker
                        .as_ref()
                        .map(|picker| picker.applying)
                        .unwrap_or(false);
                let was_open = app.rewind_picker.is_some();
                let method = handle_key(&mut app, key);
                if !was_open && app.rewind_picker.is_some() {
                    crate::e2e_observer::emit(
                        "single_worker",
                        "rewind_picker_opened",
                        serde_json::json!({"targets": 1, "selected_preview": "candidate rewind target"}),
                    );
                }
                if let Some(method) = method {
                    match method {
                        Method::RewindTo { entry_id } => {
                            rewind_submit_count += 1;
                            pending_apply = Some(std::time::Instant::now());
                            crate::e2e_observer::emit(
                                "single_worker",
                                "rewind_submit_sent",
                                serde_json::json!({
                                    "entry_id": entry_id,
                                    "submit_count": rewind_submit_count,
                                }),
                            );
                        }
                        _ => {}
                    }
                } else if duplicate_enter_pending {
                    crate::e2e_observer::emit(
                        "single_worker",
                        "rewind_duplicate_enter_suppressed",
                        serde_json::json!({ "submit_count": rewind_submit_count }),
                    );
                }
                needs_draw = true;
            }
            E2eRewindInput::Terminal(TermEvent::Mouse(_))
            | E2eRewindInput::Terminal(TermEvent::Resize(_, _))
            | E2eRewindInput::Tick => {
                needs_draw = true;
            }
            E2eRewindInput::TerminalClosed => break,
            E2eRewindInput::Terminal(_) => {}
        }

        if let Some(submitted_at) = pending_apply {
            if submitted_at.elapsed() >= apply_delay {
                app.handle_worker_event(Event::RewindApplied {
                    session: protocol::SessionSnapshot {
                        pending_submissions: protocol::PendingSubmissionsSnapshot::default(),
                        entries: Vec::new(),
                    },
                    input: vec![Segment::text("rewind-live-refresh")],
                    summary: RewindSummary {
                        truncated_to_entries: 1,
                        discarded_entries: 2,
                        tool_side_effect_warning: false,
                    },
                });
                pending_apply = None;
                let composer_text = Segment::flatten_to_text(&app.input.submit_segments());
                crate::e2e_observer::emit(
                    "single_worker",
                    "rewind_applied",
                    serde_json::json!({
                        "composer_text": composer_text,
                        "submit_count": rewind_submit_count,
                    }),
                );
                needs_draw = true;
            }
        }

        if app.quit {
            break;
        }
        if needs_draw {
            terminal.draw(|frame| ui::draw(frame, &mut app))?;
        }
    }

    Ok(())
}

#[cfg(feature = "e2e-test")]
enum E2eRewindInput {
    Terminal(TermEvent),
    TerminalClosed,
    Tick,
}

enum LoopInput<P> {
    Terminal(TerminalEventResult),
    Worker(P),
    Upload(AttachmentUploadResult),
    Tick,
}

async fn next_loop_input<P, F, T>(
    term_rx: &mut mpsc::UnboundedReceiver<TerminalEventResult>,
    upload_rx: &mut mpsc::UnboundedReceiver<AttachmentUploadResult>,
    connected: bool,
    pod_next: F,
    animate: bool,
    animation_tick: T,
) -> LoopInput<P>
where
    F: Future<Output = P>,
    T: Future,
{
    tokio::select! {
        biased;

        term_event = term_rx.recv() => {
            LoopInput::Terminal(term_event.unwrap_or_else(|| {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "terminal event reader stopped",
                ))
            }))
        }
        upload = upload_rx.recv() => {
            LoopInput::Upload(upload.unwrap_or_else(|| AttachmentUploadResult { id: String::new(), result: Err("attachment upload queue stopped".into()) }))
        }
        event = pod_next, if connected => LoopInput::Worker(event),
        _ = animation_tick, if animate => LoopInput::Tick,
    }
}

async fn drain_terminal_events<T: Socket>(
    app: &mut App,
    client: &mut ConsoleConnection<T>,
    term_rx: &mut mpsc::UnboundedReceiver<TerminalEventResult>,
    upload_tx: &mpsc::UnboundedSender<AttachmentUploadResult>,
) -> Result<bool, Box<dyn std::error::Error>> {
    let mut handled = false;
    for _ in 0..TERMINAL_EVENT_DRAIN_LIMIT {
        match term_rx.try_recv() {
            Ok(event) => {
                handled = true;
                handle_terminal_event(app, client, upload_tx, event?).await?;
                if app.quit {
                    break;
                }
            }
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                return Err(Box::new(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "terminal event reader stopped",
                )));
            }
        }
    }
    Ok(handled)
}

enum ConsoleEvent {
    Parent(Option<Event>),
    InternalWorker {
        session_id: String,
        delivery: InternalWorkerDelivery,
    },
}

async fn handle_console_event<T: Socket>(
    app: &mut App,
    client: &mut ConsoleConnection<T>,
    event: ConsoleEvent,
) -> Result<(), Box<dyn std::error::Error>> {
    match event {
        ConsoleEvent::Parent(Some(event)) => {
            let refresh_model = matches!(event, Event::Snapshot { .. } | Event::Greeting { .. });
            if matches!(event, Event::Error { .. }) {
                app.model_config_delivery_failed();
                app.config_settings_delivery_failed();
                app.config_settings_delivery_failed();
            }
            if matches!(event, Event::Snapshot { .. }) {
                // Reconnect rebuilds the selected body from its own snapshot,
                // never from the parent's discovery-only metadata.
                if let Some(old) = client.internal_worker.take() {
                    app.end_internal_worker_subscription(&old.session_id);
                }
            }
            if client.observe_worker_event(&event) {
                app.clear_actionbar_notice();
            }
            if let Some(method) = app.handle_worker_event(event) {
                send_console_method(app, client, &method).await?;
            }
            if refresh_model {
                let method = app.refresh_model_config();
                send_console_method(app, client, &method).await?;
            }
            client.sync_internal_worker(app);
        }
        ConsoleEvent::Parent(None) => {
            if let Some(old) = client.internal_worker.take() {
                app.end_internal_worker_subscription(&old.session_id);
            }
            app.cancel_completion();
            app.connected = false;
            app.model_config_delivery_failed();
            app.config_settings_delivery_failed();
            app.mark_orphan_compacts_incomplete();
            app.push_error("Connection lost");
        }
        ConsoleEvent::InternalWorker {
            session_id,
            delivery,
        } => {
            if app.selected_internal_worker_session_id() == Some(session_id.as_str()) {
                match delivery {
                    InternalWorkerDelivery::Event(event) => {
                        app.handle_internal_worker_subscription_event(&session_id, event)
                    }
                    InternalWorkerDelivery::Unavailable(error) => {
                        app.fail_internal_worker_subscription(&session_id, error)
                    }
                }
            }
        }
    }
    Ok(())
}

async fn drain_worker_events<T: Socket>(
    app: &mut App,
    client: &mut ConsoleConnection<T>,
) -> Result<bool, Box<dyn std::error::Error>> {
    let mut handled = false;
    for _ in 0..POD_EVENT_DRAIN_LIMIT {
        match client.try_next_console_event()? {
            Some(event) => {
                handled = true;
                handle_console_event(app, client, event).await?;
            }
            None => break,
        }
    }
    Ok(handled)
}

async fn run_loop<T: Socket>(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    client: &mut ConsoleConnection<T>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (_terminal_reader, mut term_rx) = TerminalEventReader::spawn()?;
    let (upload_tx, mut upload_rx) = mpsc::unbounded_channel();
    let mut animation_tick = tokio::time::interval(Duration::from_millis(80));
    animation_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    terminal.draw(|f| ui::draw(f, app))?;

    loop {
        if app.quit {
            break;
        }

        let handled_term_event =
            drain_terminal_events(app, client, &mut term_rx, &upload_tx).await?;
        if app.quit {
            break;
        }
        client.sync_internal_worker(app);
        let handled_worker_event = drain_worker_events(app, client).await?;
        if handled_term_event || handled_worker_event {
            terminal.draw(|f| ui::draw(f, app))?;
            continue;
        }

        match next_loop_input(
            &mut term_rx,
            &mut upload_rx,
            app.connected,
            client.next_console_event(),
            app.running
                || app.selected_worker_view().running
                || app.model_config_needs_tick()
                || app.config_settings_needs_tick(),
            animation_tick.tick(),
        )
        .await
        {
            LoopInput::Terminal(term_event) => {
                handle_terminal_event(app, client, &upload_tx, term_event?).await?;
            }
            LoopInput::Upload(result) => client.finish_upload(app, result).await,
            LoopInput::Worker(event) => handle_console_event(app, client, event?).await?,
            LoopInput::Tick => {
                app.expire_model_config();
                app.expire_config_settings();
            }
        }

        terminal.draw(|f| ui::draw(f, app))?;
    }

    Ok(())
}

async fn client_file_completions(prefix: &str) -> Vec<protocol::CompletionEntry> {
    let (directory, leaf, displayed) = match prefix.rsplit_once('/') {
        Some((directory, leaf)) => (
            if directory.is_empty() { "/" } else { directory },
            leaf,
            format!("{directory}/"),
        ),
        None => (".", prefix, String::new()),
    };
    let Ok(mut reader) = tokio::fs::read_dir(directory).await else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    // Keep directory discovery bounded and local; never send a client path to Worker.
    let mut visited = 0;
    while let Ok(Some(entry)) = reader.next_entry().await {
        visited += 1;
        if visited > 4096 {
            break;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.starts_with(leaf) {
            continue;
        }
        let is_dir = entry
            .metadata()
            .await
            .is_ok_and(|metadata| metadata.is_dir());
        if !is_dir && attachment_media_type(&entry.path()).is_none() {
            continue;
        }
        entries.push(protocol::CompletionEntry {
            value: format!("{displayed}{name}"),
            is_dir,
            ..Default::default()
        });
    }
    entries.sort_by(|a, b| a.value.cmp(&b.value));
    entries.truncate(100);
    entries
}

async fn send_console_method<T: Socket>(
    app: &mut App,
    client: &mut ConsoleConnection<T>,
    method: &Method,
) -> Result<(), Box<dyn std::error::Error>> {
    if matches!(
        method,
        Method::Submit { .. }
            | Method::Notify { .. }
            | Method::Resume { .. }
            | Method::ContinuePending { .. }
    ) && app.model_config_blocks_run()
    {
        app.restore_unsent_run(method);
        return Ok(());
    }
    if let Method::ListCompletions {
        kind: protocol::CompletionKind::FeatureArgument,
        prefix,
        context: Some(context),
        request_id,
    } = method
    {
        if app.is_client_file_completion(context) {
            let entries = client_file_completions(prefix).await;
            app.handle_worker_event(Event::Completions {
                request_id: request_id.clone(),
                kind: protocol::CompletionKind::FeatureArgument,
                prefix: prefix.clone(),
                context: Some(context.clone()),
                entries,
            });
            return Ok(());
        }
    }
    if matches!(method, Method::Submit { .. }) && client.has_active_uploads() {
        app.restore_unsent_run(method);
        app.flash_actionbar_notice(
            "Attachment upload is still in progress; wait for its composer chip.",
            ActionbarNoticeLevel::Info,
            ActionbarNoticeSource::Tui,
            Duration::from_secs(60 * 60),
        );
        return Ok(());
    }

    let sends_attachments = matches!(
        method,
        Method::Submit { input, .. }
            if input.iter().any(|segment| matches!(segment, Segment::UploadedFile { .. }))
    );
    if let Err(error) = client.send(method).await {
        if matches!(
            method,
            Method::ConfigList { .. } | Method::ConfigGet { .. } | Method::ConfigSet { .. }
        ) {
            app.model_config_delivery_failed();
            app.config_settings_delivery_failed();
            app.push_error(format!("Settings delivery failed: {error}. The outcome may be unknown; no new change was retried automatically."));
            return Ok(());
        }
        if matches!(method, Method::Submit { .. } | Method::Notify { .. }) {
            app.restore_unsent_run(method);
            app.push_error(format!(
                "Input delivery failed: {error}. Acceptance is unknown; retry with the same send action."
            ));
            app.flash_actionbar_notice(
                "Input delivery failed; draft retained for an exact-request retry.",
                ActionbarNoticeLevel::Error,
                ActionbarNoticeSource::Tui,
                Duration::from_secs(60 * 60),
            );
            return Ok(());
        }
        return Err(error);
    }
    if sends_attachments {
        app.flash_actionbar_notice(
            "Submitting attachments; waiting for Worker acceptance…",
            ActionbarNoticeLevel::Info,
            ActionbarNoticeSource::Tui,
            Duration::from_secs(60 * 60),
        );
    }
    Ok(())
}

async fn handle_terminal_event<T: Socket>(
    app: &mut App,
    client: &mut ConsoleConnection<T>,
    upload_tx: &mpsc::UnboundedSender<AttachmentUploadResult>,
    event: TermEvent,
) -> Result<(), Box<dyn std::error::Error>> {
    match event {
        TermEvent::Key(key) => {
            if key.code == KeyCode::Enter
                && key.modifiers == KeyModifiers::ALT
                && key.kind == crossterm::event::KeyEventKind::Press
            {
                if let Some(id) = app.input.adjacent_failed_attachment() {
                    if let Some(upload) = client.staged_uploads.get(&id) {
                        let path = upload.path.clone();
                        client.start_upload(path, id.clone(), upload_tx.clone())?;
                        app.input.retry_attachment_stage(&id);
                    }
                    return Ok(());
                }
            }
            if let Some(method) = handle_key(app, key) {
                send_console_method(app, client, &method).await?;
            }
            for (invocation_id, path) in app.attachment_invocations() {
                let id = uuid::Uuid::now_v7().to_string();
                let file_name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                match client.start_upload(path, id.clone(), upload_tx.clone()) {
                    Ok(()) => {
                        app.input.stage_attachment(&invocation_id, id, file_name);
                        app.flash_actionbar_notice(
                            "Uploading attachment; delete its chip to cancel.",
                            ActionbarNoticeLevel::Info,
                            ActionbarNoticeSource::Tui,
                            Duration::from_secs(30),
                        );
                    }
                    Err(error) => app.push_error(format!("Attachment upload failed: {error}")),
                }
            }
            let visible_stages = app.input.attachment_stage_ids();
            let orphaned = client
                .staged_uploads
                .iter()
                .filter(|(id, upload)| upload.reference.is_none() && !visible_stages.contains(id))
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            for id in orphaned {
                client.cancel_stage(&id).await;
            }
            for id in app.input.take_removed_attachment_stages() {
                client.cancel_stage(&id).await;
            }
            for reference in app.input.take_removed_uploaded_files() {
                client.delete_draft_attachment(&reference).await;
            }
        }
        TermEvent::Mouse(mouse) => {
            handle_mouse(app, mouse);
        }
        TermEvent::Paste(s) => {
            app.insert_paste(s);
        }
        TermEvent::Resize(_, _) => {
            // No-op: next draw repaints in full.
        }
        _ => {}
    }
    Ok(())
}

/// Lines per wheel notch. Faster than Shift+↑/↓ (which is 1 line) so
/// hand-rolling through long histories isn't tedious, but slow enough
/// that a single notch doesn't blow past the section the user is
/// looking for.
const WHEEL_LINES: usize = 3;

/// Lines to advance per PageUp / PageDown when the task side pane is
/// open. Calibrated so a couple of presses moves through one entry's
/// subject + description block.
const PANE_SCROLL_LINES: usize = 5;

fn handle_mouse(app: &mut App, mouse: MouseEvent) {
    let rewind_picker_open = app.rewind_picker.is_some();
    let view = app.selected_worker_view_mut();
    match mouse.kind {
        MouseEventKind::ScrollUp => {
            view.text_selection.clear();
            view.scroll.scroll_up(WHEEL_LINES);
        }
        MouseEventKind::ScrollDown => {
            view.text_selection.clear();
            view.scroll.scroll_down(WHEEL_LINES);
        }
        MouseEventKind::Down(MouseButton::Left) if !rewind_picker_open => {
            if !view.text_selection.begin_drag(mouse.column, mouse.row) {
                view.text_selection.clear();
            }
        }
        MouseEventKind::Drag(MouseButton::Left) if !rewind_picker_open => {
            view.text_selection.update_drag(mouse.column, mouse.row);
        }
        MouseEventKind::Up(MouseButton::Left) if !rewind_picker_open => {
            view.text_selection.finish_drag(mouse.column, mouse.row);
        }
        _ => {}
    }
}

fn apply_composer_edit_action(app: &mut App, action: ComposerEditAction) -> Option<Method> {
    match action {
        ComposerEditAction::InsertChar(c) => app.insert_char(c),
        ComposerEditAction::InsertNewline => app.insert_newline(),
        ComposerEditAction::DeleteBefore => app.delete_char_before(),
        ComposerEditAction::DeleteAfter => app.delete_char_after(),
        ComposerEditAction::DeleteWordBefore => app.delete_word_before_cursor(),
        ComposerEditAction::MoveLeft => app.move_cursor_left(),
        ComposerEditAction::MoveRight => app.move_cursor_right(),
        ComposerEditAction::MoveWordLeft => app.move_cursor_word_left(),
        ComposerEditAction::MoveWordRight => app.move_cursor_word_right(),
        ComposerEditAction::MoveStart => app.move_cursor_start(),
        ComposerEditAction::MoveHome => app.move_cursor_home(),
        ComposerEditAction::MoveEnd => app.move_cursor_end(),
        ComposerEditAction::MoveUp => app.move_cursor_up(),
        ComposerEditAction::MoveDown => app.move_cursor_down(),
    }
    app.refresh_completion()
}

fn handle_key(app: &mut App, key: KeyEvent) -> Option<Method> {
    if key.kind == crossterm::event::KeyEventKind::Release
        || (key.code == KeyCode::Enter && key.kind == crossterm::event::KeyEventKind::Repeat)
    {
        return None;
    }
    if key.code == KeyCode::Enter
        && key.modifiers == KeyModifiers::ALT
        && !app.is_command_mode()
        && app.input.adjacent_feature_invocation().is_some()
    {
        return app.edit_adjacent_feature_invocation();
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    // Modifier-key bindings.
    if let Some(method) = match key.code {
        KeyCode::Up if shift => {
            app.selected_worker_view_mut().scroll.scroll_up(1);
            Some(None)
        }
        KeyCode::Down if shift => {
            app.selected_worker_view_mut().scroll.scroll_down(1);
            Some(None)
        }
        KeyCode::Home if ctrl => {
            app.selected_worker_view_mut().scroll.to_top();
            Some(None)
        }
        KeyCode::End if ctrl => {
            app.selected_worker_view_mut().scroll.to_bottom();
            Some(None)
        }
        KeyCode::Char('[') if ctrl => {
            app.selected_worker_view_mut().scroll.jump_prev_turn();
            Some(None)
        }
        KeyCode::Char(']') if ctrl => {
            app.selected_worker_view_mut().scroll.jump_next_turn();
            Some(None)
        }
        KeyCode::Char('o') if ctrl => {
            app.cycle_mode();
            Some(None)
        }
        KeyCode::Char('t') if ctrl => {
            app.toggle_task_pane();
            Some(None)
        }
        KeyCode::Char(c) if c.eq_ignore_ascii_case(&'r') && ctrl => {
            Some(app.request_rewind_picker())
        }
        _ if composer_edit_action(key).is_some_and(ComposerEditAction::is_modifier_action) => {
            if app.is_command_mode()
                && matches!(
                    composer_edit_action(key),
                    Some(ComposerEditAction::InsertNewline)
                )
            {
                Some(None)
            } else {
                Some(apply_composer_edit_action(
                    app,
                    composer_edit_action(key).expect("checked above"),
                ))
            }
        }
        KeyCode::Char('u') if ctrl && app.is_command_mode() => {
            app.clear_command_input();
            Some(None)
        }
        KeyCode::Char(c)
            if c.eq_ignore_ascii_case(&'d') && alt && !ctrl && !app.is_command_mode() =>
        {
            Some(
                app.next_queued_input_preview()
                    .map(str::to_owned)
                    .map(|submission_id| app.cancel_pending_method(submission_id)),
            )
        }
        KeyCode::Char(c)
            if c.eq_ignore_ascii_case(&'n') && alt && !ctrl && !app.is_command_mode() =>
        {
            Some(app.submit_notify_input())
        }
        KeyCode::Char(c)
            if c.eq_ignore_ascii_case(&'q') && alt && !ctrl && !app.is_command_mode() =>
        {
            Some(app.continue_pending_method())
        }
        KeyCode::Char(c) if c.eq_ignore_ascii_case(&'c') && alt && !ctrl => {
            Some(Some(app.clear_pending_method()))
        }
        KeyCode::Char('c') if ctrl => Some(handle_pause_or_quit(app)),
        KeyCode::Char('x') if ctrl => Some(handle_cancel_or_shutdown(app)),
        KeyCode::Char('d') if ctrl => {
            app.quit = true;
            Some(None)
        }
        KeyCode::Enter if alt => {
            if app.is_command_mode() {
                Some(None)
            } else {
                app.insert_newline();
                Some(app.refresh_completion())
            }
        }
        _ => None,
    } {
        return method;
    }

    // Unbound Ctrl+Char keys are ignored before the text-input path so
    // holding Ctrl while typing never inserts control characters.
    if ctrl && matches!(key.code, KeyCode::Char(_)) {
        return None;
    }

    // Scroll / navigation. PageUp / PageDown defaults to history; while
    // the task pane is open it scrolls the pane instead so the user can
    // browse past entries without first closing the pane.
    match key.code {
        KeyCode::PageUp => {
            if app.task_pane_open {
                app.scroll_task_pane_up(PANE_SCROLL_LINES);
            } else {
                app.selected_worker_view_mut().scroll.page_up();
            }
            return None;
        }
        KeyCode::PageDown => {
            if app.task_pane_open {
                app.scroll_task_pane_down(PANE_SCROLL_LINES);
            } else {
                app.selected_worker_view_mut().scroll.page_down();
            }
            return None;
        }
        _ => {}
    }

    if app.is_command_mode() {
        return handle_command_key(app, key);
    }

    if app.rewind_picker.is_some() {
        match key.code {
            KeyCode::Esc => {
                app.cancel_rewind_picker();
                return None;
            }
            KeyCode::Enter => return app.submit_rewind_picker(),
            KeyCode::Up => {
                app.rewind_picker_up();
                return None;
            }
            KeyCode::Down => {
                app.rewind_picker_down();
                return None;
            }
            _ => {}
        }
    }

    // Composer send shortcuts must precede completion acceptance. Command and
    // rewind modes above retain their own Enter semantics.
    if key.code == KeyCode::Enter && ctrl && !alt {
        return if shift {
            app.submit_queue_input()
        } else {
            app.submit_default_input()
        };
    }

    // Completion popup overrides — only when there's something to
    // navigate / commit. An empty popup (request in flight) falls
    // through to the default behaviour.
    if app.completion.as_ref().is_some_and(|c| c.is_active()) {
        match key.code {
            KeyCode::Tab if !alt => {
                // Insert the selected entry as raw text and let the
                // re-triggered popup fetch fresh candidates (drill-in
                // for directories, narrow-to-exact for files).
                return app.apply_completion_text();
            }
            KeyCode::Enter if !alt => {
                // While the popup has selectable entries, Enter
                // commits the selection rather than submitting the
                // message. The selected entry wins regardless of how
                // much of its value the user has typed — Enter on a
                // popup entry is "accept this suggestion". Directory
                // entries are the exception: they fall through to
                // text insertion so the popup re-fetches children
                // for drill-in. After a successful chip we append a
                // trailing space so the user can keep writing without
                // a manual separator (the Space path already has the
                // space the user typed, so it's not needed there).
                if app.chipify_selected_completion_if_committable() {
                    app.insert_char(' ');
                    return None;
                }
                return app.apply_completion_text();
            }
            KeyCode::Up => {
                app.move_completion_up();
                return None;
            }
            KeyCode::Down => {
                app.move_completion_down();
                return None;
            }
            KeyCode::Esc => {
                app.cancel_completion();
                return None;
            }
            _ => {}
        }
    }

    if key.code == KeyCode::Tab && key.modifiers.is_empty() && app.completion.is_none() {
        app.cycle_worker_view();
        return None;
    }

    if key.modifiers.is_empty() {
        match key.code {
            KeyCode::Esc if app.selected_worker_view_mut().text_selection.clear() => return None,
            KeyCode::Char('y') if app.selected_worker_view().text_selection.has_selection() => {
                if !copy_selection_to_terminal(app) {
                    app.selected_worker_view_mut().text_selection.clear();
                    app.flash_actionbar_notice(
                        "Selection contains no copyable text.",
                        ActionbarNoticeLevel::Warn,
                        ActionbarNoticeSource::Tui,
                        Duration::from_secs(3),
                    );
                }
                return None;
            }
            _ => {}
        }
    }

    match key.code {
        KeyCode::Esc => {
            // Close the popup if it's still showing (covers the
            // request-in-flight case where `is_active()` was false).
            app.cancel_completion();
            None
        }
        KeyCode::Enter if key.modifiers.is_empty() && app.paused && app.composer_is_blank() => {
            app.submit_input()
        }
        KeyCode::Enter if !ctrl && !alt => {
            apply_composer_edit_action(app, ComposerEditAction::InsertNewline)
        }
        _ if composer_edit_action(key).is_some() => {
            match composer_edit_action(key).expect("checked above") {
                ComposerEditAction::MoveUp => {
                    if app.can_browse_input_history_older() && app.browse_input_history_older() {
                        app.refresh_completion()
                    } else {
                        apply_composer_edit_action(app, ComposerEditAction::MoveUp)
                    }
                }
                ComposerEditAction::MoveDown => {
                    if app.can_browse_input_history_newer() && app.browse_input_history_newer() {
                        app.refresh_completion()
                    } else {
                        apply_composer_edit_action(app, ComposerEditAction::MoveDown)
                    }
                }
                ComposerEditAction::InsertChar(':') if !alt && app.input.is_empty() => {
                    app.enter_command_mode();
                    None
                }
                ComposerEditAction::InsertChar(c) => {
                    // Whitespace ends an in-flight completion token. Try the
                    // auto-confirm path first so an exact match (e.g. typed
                    // `@src/main.rs` matches the only popup entry) becomes a
                    // chip on the way out. Directories also commit here —
                    // ending with a space is an explicit "I want this dir"
                    // signal, not a drill-in.
                    if c.is_whitespace() {
                        app.chipify_completion_if_exact_match();
                    }
                    apply_composer_edit_action(app, ComposerEditAction::InsertChar(c))
                }
                action => apply_composer_edit_action(app, action),
            }
        }
        _ => None,
    }
}

fn handle_command_key(app: &mut App, key: KeyEvent) -> Option<Method> {
    match key.code {
        KeyCode::Esc => {
            app.exit_command_mode();
            None
        }
        KeyCode::Enter => app.submit_command_with_completion(),
        KeyCode::Backspace => {
            if app.command_text().is_empty() {
                app.exit_command_mode();
            } else {
                app.delete_char_before();
            }
            None
        }
        KeyCode::Delete => {
            app.delete_char_after();
            None
        }
        KeyCode::Left => {
            app.move_cursor_left();
            None
        }
        KeyCode::Right => {
            app.move_cursor_right();
            None
        }
        KeyCode::Up => {
            if app.command_completion_active() {
                app.move_command_completion_up();
            } else {
                app.move_cursor_up();
            }
            None
        }
        KeyCode::Down => {
            if app.command_completion_active() {
                app.move_command_completion_down();
            } else {
                app.move_cursor_down();
            }
            None
        }
        KeyCode::Home => {
            app.move_cursor_home();
            None
        }
        KeyCode::End => {
            app.move_cursor_end();
            None
        }
        KeyCode::Tab => {
            app.apply_command_completion();
            None
        }
        KeyCode::Char(c) => {
            if key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            {
                return None;
            }
            app.insert_char(c);
            None
        }
        _ => None,
    }
}

const CONFIRM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Running / Paused → send `Method::Cancel` immediately.
/// Idle / Stopped → 2-tap to shut down the Worker.
fn handle_cancel_or_shutdown(app: &mut App) -> Option<Method> {
    if matches!(
        app.worker_status,
        WorkerStatus::Running | WorkerStatus::Paused
    ) {
        app.shutdown_confirm = None;
        let command = app.next_command_envelope();
        return Some(Method::Cancel { command });
    }
    if let Some(pressed_at) = app.shutdown_confirm
        && pressed_at.elapsed() < CONFIRM_TIMEOUT
    {
        app.shutdown_confirm = None;
        let command = app.next_command_envelope();
        return Some(Method::Shutdown { command });
    }
    app.shutdown_confirm = Some(std::time::Instant::now());
    app.flash_actionbar_notice(
        "Press Ctrl-X again within 3 s to shut down the Worker.",
        ActionbarNoticeLevel::Warn,
        ActionbarNoticeSource::Tui,
        CONFIRM_TIMEOUT,
    );
    None
}

/// Running → send `Method::Pause`.
/// Idle / Paused → 2-tap to quit the TUI (the Worker keeps running).
fn handle_pause_or_quit(app: &mut App) -> Option<Method> {
    if app.worker_status == WorkerStatus::Running {
        let command = app.next_command_envelope();
        return Some(Method::Pause { command });
    }
    if let Some(t) = app.quit_confirm
        && t.elapsed() < CONFIRM_TIMEOUT
    {
        app.quit_confirm = None;
        app.quit = true;
        return None;
    }
    app.quit_confirm = Some(std::time::Instant::now());
    app.flash_actionbar_notice(
        "Press Ctrl-C again within 3 s to exit the TUI (the Worker keeps running).",
        ActionbarNoticeLevel::Warn,
        ActionbarNoticeSource::Tui,
        CONFIRM_TIMEOUT,
    );
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_selection::{HistoryViewport, SelectionRow};
    use async_trait::async_trait;
    use protocol::{Event, Segment, UploadedFileAvailability, UploadedFileRef, WorkerStatus};

    #[test]
    fn standalone_console_starts_with_in_process_connection_ready() {
        let temp = tempfile::tempdir().expect("tempdir");
        let app = standalone_console_app("standalone".to_string(), temp.path());

        assert!(app.connected);
    }

    #[test]
    fn feature_invocation_alt_enter_reopens_chip_but_preserves_plain_newline_and_key_release_behavior()
     {
        use crate::invocation_tests::descriptor;
        let invocation = protocol::parse_feature_invocation("/run(x)", 0, &descriptor(), "id")
            .unwrap()
            .invocation;
        let mut app = App::new("test".into());
        app.input
            .replace_with_segments(&[Segment::FeatureInvoke { invocation }]);
        assert!(matches!(
            handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)),
            Some(Method::ListCompletions {
                kind: protocol::CompletionKind::Feature,
                ..
            })
        ));
        app.handle_worker_event(Event::Completions {
            request_id: app.completion_request_id(),
            kind: protocol::CompletionKind::Feature,
            prefix: "run".into(),
            context: None,
            entries: vec![protocol::CompletionEntry {
                value: "run".into(),
                invocation: Some(descriptor()),
                ..Default::default()
            }],
        });
        assert_eq!(app.input.plain_text(), "/run(path=\"x\")");
        let mut plain = App::new("test".into());
        plain.input.insert_str("committed 日本語");
        handle_key(&mut plain, KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        assert_eq!(plain.input.plain_text(), "committed 日本語\n");
        let before = plain.input.submit_segments();
        handle_key(
            &mut plain,
            KeyEvent {
                code: KeyCode::Enter,
                modifiers: KeyModifiers::NONE,
                kind: crossterm::event::KeyEventKind::Release,
                state: crossterm::event::KeyEventState::NONE,
            },
        );
        assert_eq!(plain.input.submit_segments(), before);
    }

    fn attachment_test_connection() -> ConsoleConnection<FailOnceSocket> {
        ConsoleConnection {
            client: Client::new(FailOnceSocket {
                fail_next_send: false,
            }),
            standalone_host: None,
            backend_target: None,
            staged_uploads: HashMap::new(),
            typed_submissions: HashMap::new(),
            active_uploads: 0,
            internal_worker: None,
            poll_internal_worker_first: false,
        }
    }

    #[tokio::test]
    async fn attachment_staging_completion_replaces_its_chip_not_the_current_cursor() {
        use crate::invocation_tests::{descriptor, uploaded_file};
        let mut app = App::new("test".into());
        let invocation = protocol::parse_feature_invocation("/run(x)", 0, &descriptor(), "invoke")
            .unwrap()
            .invocation;
        app.input.replace_with_segments(&[
            Segment::FeatureInvoke { invocation },
            Segment::text(" following prose"),
        ]);
        app.input
            .stage_attachment("invoke", "stage".into(), "a.txt".into());
        app.input.move_home();
        app.input.insert_str("prefix ");
        let mut connection = attachment_test_connection();
        connection.staged_uploads.insert(
            "stage".into(),
            StagedUpload {
                path: "a.txt".into(),
                task: None,
                reference: None,
            },
        );
        connection
            .finish_upload(
                &mut app,
                AttachmentUploadResult {
                    id: "stage".into(),
                    result: Ok(uploaded_file()),
                },
            )
            .await;
        assert_eq!(
            app.input.submit_segments(),
            vec![
                Segment::text("prefix "),
                Segment::UploadedFile {
                    file: uploaded_file()
                },
                Segment::text(" following prose")
            ]
        );
        app.input.insert_str("cursor remains ");
        assert!(app.input.plain_text().starts_with("prefix cursor remains "));
    }

    #[tokio::test]
    async fn attachment_removed_staging_and_failed_retry_keep_exact_resource_ownership() {
        use crate::invocation_tests::{descriptor, uploaded_file};
        let mut app = App::new("test".into());
        let invocation = protocol::parse_feature_invocation("/run(x)", 0, &descriptor(), "invoke")
            .unwrap()
            .invocation;
        app.input
            .replace_with_segments(&[Segment::FeatureInvoke { invocation }]);
        app.input
            .stage_attachment("invoke", "stage".into(), "a.txt".into());
        let mut connection = attachment_test_connection();
        connection.staged_uploads.insert(
            "stage".into(),
            StagedUpload {
                path: "a.txt".into(),
                task: None,
                reference: None,
            },
        );
        connection
            .finish_upload(
                &mut app,
                AttachmentUploadResult {
                    id: "stage".into(),
                    result: Err("temporary".into()),
                },
            )
            .await;
        assert_eq!(
            app.input.adjacent_failed_attachment().as_deref(),
            Some("stage")
        );
        assert_eq!(
            connection.staged_uploads["stage"].path,
            PathBuf::from("a.txt")
        );
        app.input.retry_attachment_stage("stage");
        assert!(app.input.adjacent_failed_attachment().is_none());
        app.input.delete_word_before();
        for id in app.input.take_removed_attachment_stages() {
            connection.cancel_stage(&id).await;
        }
        assert!(connection.staged_uploads.is_empty());
        connection
            .finish_upload(
                &mut app,
                AttachmentUploadResult {
                    id: "stage".into(),
                    result: Ok(uploaded_file()),
                },
            )
            .await;
        assert!(app.input.is_empty());
        assert!(connection.staged_uploads.is_empty());
    }

    #[tokio::test]
    async fn attachment_acceptance_transfers_ownership_before_queue_execution_and_history_delete() {
        use crate::invocation_tests::uploaded_file;
        let mut connection = attachment_test_connection();
        let reference = uploaded_file();
        connection.staged_uploads.insert(
            "stage".into(),
            StagedUpload {
                path: "a.txt".into(),
                task: None,
                reference: Some(reference.clone()),
            },
        );
        let method = Method::Submit {
            submission_request_id: "request".into(),
            input: vec![Segment::UploadedFile {
                file: reference.clone(),
            }],
        };
        connection.send(&method).await.unwrap();
        connection.delete_draft_attachment(&reference).await;
        assert_eq!(
            connection.staged_uploads.len(),
            1,
            "in-flight resources must be protected"
        );
        connection.observe_worker_event(&Event::Error {
            code: protocol::ErrorCode::ProviderError,
            message: "unrelated provider error".into(),
        });
        assert_eq!(connection.typed_submissions.len(), 1);
        assert!(
            !connection.observe_worker_event(&Event::SubmissionAccepted {
                outcome: protocol::SubmissionOutcome::Accepted,
                submission_request_id: "other".into(),
                submission_id: "other-submission".into(),
                disposition: protocol::SubmissionDisposition::Queued
            })
        );
        assert!(connection.observe_worker_event(&Event::SubmissionAccepted {
            outcome: protocol::SubmissionOutcome::Accepted,
            submission_request_id: "request".into(),
            submission_id: "submission".into(),
            disposition: protocol::SubmissionDisposition::Queued
        }));
        assert!(connection.staged_uploads.is_empty());
        connection.delete_draft_attachment(&reference).await;
        connection.shutdown().await.unwrap();
        assert!(
            connection.staged_uploads.is_empty(),
            "accepted resources never reenter unsent ownership"
        );
    }

    #[tokio::test]
    async fn attachment_rejection_is_request_scoped_and_restores_typed_retry() {
        use crate::invocation_tests::uploaded_file;
        let mut connection = attachment_test_connection();
        let reference = uploaded_file();
        connection.staged_uploads.insert(
            "stage".into(),
            StagedUpload {
                path: "a.txt".into(),
                task: None,
                reference: Some(reference.clone()),
            },
        );
        let mut app = App::new("test".into());
        app.input.replace_with_segments(&[Segment::UploadedFile {
            file: reference.clone(),
        }]);
        let first = app.submit_input().unwrap();
        let Method::Submit {
            submission_request_id: first_id,
            ..
        } = &first
        else {
            unreachable!()
        };
        let second = Method::Submit {
            submission_request_id: "second".into(),
            input: vec![Segment::UploadedFile {
                file: UploadedFileRef {
                    artifact_id: "second-artifact".into(),
                    ..reference.clone()
                },
            }],
        };
        connection.send(&first).await.unwrap();
        connection.send(&second).await.unwrap();
        let rejection = Event::SubmissionRejected {
            submission_request_id: first_id.clone(),
            message: "rejected".into(),
        };
        connection.observe_worker_event(&rejection);
        app.handle_worker_event(rejection);
        assert_eq!(connection.typed_submissions.len(), 1);
        assert!(connection.typed_submissions.contains_key("second"));
        assert_eq!(
            app.input.submit_segments(),
            vec![Segment::UploadedFile {
                file: reference.clone()
            }]
        );
        connection.delete_draft_attachment(&reference).await;
        assert!(connection.staged_uploads.is_empty());
    }

    #[tokio::test]
    async fn attachment_retry_returning_committed_resource_never_acquires_delete_ownership() {
        use crate::invocation_tests::{descriptor, uploaded_file};
        let invocation = protocol::parse_feature_invocation("/run(x)", 0, &descriptor(), "invoke")
            .unwrap()
            .invocation;
        let mut app = App::new("test".into());
        app.input
            .replace_with_segments(&[Segment::FeatureInvoke { invocation }]);
        app.input
            .stage_attachment("invoke", "stage".into(), "a.txt".into());
        let mut connection = attachment_test_connection();
        connection.staged_uploads.insert(
            "stage".into(),
            StagedUpload {
                path: "a.txt".into(),
                task: None,
                reference: None,
            },
        );
        let file = UploadedFileRef {
            source_entry_id: Some("committed-entry".into()),
            ..uploaded_file()
        };
        connection
            .finish_upload(
                &mut app,
                AttachmentUploadResult {
                    id: "stage".into(),
                    result: Ok(file.clone()),
                },
            )
            .await;
        assert_eq!(
            app.input.submit_segments(),
            vec![Segment::UploadedFile { file: file.clone() }]
        );
        assert!(connection.staged_uploads.is_empty());
        app.input.delete_before();
        connection.delete_draft_attachment(&file).await;
        assert!(connection.staged_uploads.is_empty());
    }

    #[tokio::test]
    async fn attachment_local_completion_aba_echoes_nonce_and_ignores_prior_request() {
        use crate::invocation_tests::{attachment_descriptor, select};
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("資料 a.txt"), "data").unwrap();
        let mut app = App::new("test".into());
        select(&mut app, attachment_descriptor(), "add-file");
        let prefix = format!("{}/", temp.path().display());
        app.input
            .insert_str(protocol::quote_invocation_string(&prefix).trim_end_matches('"'));
        let old = app.refresh_completion().unwrap();
        app.insert_char('x');
        app.delete_char_before();
        let current = app.refresh_completion().unwrap();
        let mut connection = attachment_test_connection();
        connection.client = Client::new(FailOnceSocket {
            fail_next_send: true,
        });
        send_console_method(&mut app, &mut connection, &old)
            .await
            .unwrap();
        assert!(app.completion.as_ref().unwrap().entries.is_empty());
        send_console_method(&mut app, &mut connection, &current)
            .await
            .unwrap();
        assert_eq!(app.completion.as_ref().unwrap().entries.len(), 1);
        assert!(
            app.completion.as_ref().unwrap().entries[0]
                .value
                .ends_with("資料 a.txt")
        );
    }

    #[tokio::test]
    async fn attachment_client_file_completion_is_local_bounded_and_safe_for_unicode_paths() {
        use crate::invocation_tests::{attachment_descriptor, select};
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("資料 a.txt"), "data").unwrap();
        std::fs::write(temp.path().join("unsafe.exe"), "data").unwrap();
        std::fs::create_dir(temp.path().join("nested dir")).unwrap();
        let mut app = App::new("test".into());
        select(&mut app, attachment_descriptor(), "add-file");
        let prefix = format!("{}/", temp.path().display());
        app.input
            .insert_str(&protocol::quote_invocation_string(&prefix).trim_end_matches('"'));
        let method = app.refresh_completion().unwrap();
        let mut connection = attachment_test_connection();
        // If completion is accidentally sent to Worker this deliberately failing transport fails the test.
        connection.client = Client::new(FailOnceSocket {
            fail_next_send: true,
        });
        send_console_method(&mut app, &mut connection, &method)
            .await
            .unwrap();
        let entries = &app.completion.as_ref().unwrap().entries;
        assert_eq!(entries.len(), 2);
        assert!(
            entries
                .iter()
                .any(|entry| entry.value.ends_with("資料 a.txt"))
        );
        assert!(
            entries
                .iter()
                .any(|entry| entry.is_dir && entry.value.ends_with("nested dir"))
        );
        assert!(
            !entries
                .iter()
                .any(|entry| entry.value.ends_with("unsafe.exe"))
        );
    }

    #[test]
    fn attachment_media_types_remain_restricted() {
        assert_eq!(
            attachment_media_type(Path::new("report.webp")),
            Some("image/webp")
        );
        assert_eq!(attachment_media_type(Path::new("program.exe")), None);
    }

    struct FailOnceSocket {
        fail_next_send: bool,
    }

    #[async_trait]
    impl Socket for FailOnceSocket {
        type Error = io::Error;

        async fn send(&mut self, _message: String) -> Result<(), Self::Error> {
            if std::mem::take(&mut self.fail_next_send) {
                Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "disconnected",
                ))
            } else {
                Ok(())
            }
        }

        async fn next(&mut self) -> Result<Option<String>, Self::Error> {
            Ok(None)
        }

        fn try_next(&mut self) -> Result<Option<String>, Self::Error> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn model_connect_and_command_use_correlated_transport_before_resume() {
        async fn next_method(peer: &mut client::transport::in_process::Peer) -> Method {
            let frame = tokio::time::timeout(Duration::from_secs(2), peer.next())
                .await
                .expect("settings method timeout")
                .expect("client connection closed");
            protocol::stream::decode_method(&frame).unwrap()
        }
        use protocol::{
            ConfigApplyAt, ConfigChoice, ConfigDescriptor, ConfigResponse, ConfigState,
        };
        let (socket, mut peer) = client::transport::in_process::Socket::pair();
        let mut connection = ConsoleConnection {
            client: Client::new(socket),
            standalone_host: None,
            backend_target: None,
            staged_uploads: HashMap::new(),
            typed_submissions: HashMap::new(),
            active_uploads: 0,
            internal_worker: None,
            poll_internal_worker_first: false,
        };
        let mut app = App::new("test".into());
        app.connected = true;
        handle_console_event(
            &mut app,
            &mut connection,
            ConsoleEvent::Parent(Some(Event::Snapshot {
                session: protocol::SessionSnapshot {
                    entries: vec![],
                    pending_submissions: Default::default(),
                },
                greeting: test_greeting(),
                state: protocol::WorkerStateSnapshot::initial(),
                in_flight: Default::default(),
                internal_workers: vec![],
                sub_worker_restore_diagnostics: vec![],
            })),
        )
        .await
        .unwrap();
        let Method::ConfigList { request_id } = next_method(&mut peer).await else {
            panic!("connect discovers settings");
        };
        handle_console_event(
            &mut app,
            &mut connection,
            ConsoleEvent::Parent(Some(Event::ConfigResult {
                request_id,
                result: ConfigResponse::Listed {
                    settings: vec![ConfigDescriptor {
                        key: "core.model".into(),
                        owner: "core".into(),
                        value_schema: serde_json::json!({"type":"string"}),
                        writable: true,
                        apply_at: ConfigApplyAt::RunBoundary,
                        choices: vec![ConfigChoice {
                            label: "Runtime custom".into(),
                            value: serde_json::json!("catalog/custom"),
                            metadata: None,
                        }],
                        metadata: None,
                    }],
                },
            })),
        )
        .await
        .unwrap();
        let Method::ConfigGet { request_id, .. } = next_method(&mut peer).await else {
            panic!("connect reads current state");
        };
        let state = ConfigState {
            key: "core.model".into(),
            state_sequence: 5,
            effective: serde_json::json!({"ref": "catalog/old", "reasoning": "high"}),
            pending: None,
            failure: None,
        };
        handle_console_event(
            &mut app,
            &mut connection,
            ConsoleEvent::Parent(Some(Event::ConfigResult {
                request_id,
                result: ConfigResponse::Value {
                    state: state.clone(),
                },
            })),
        )
        .await
        .unwrap();
        app.set_worker_status(WorkerStatus::Paused);
        handle_key(&mut app, key(KeyCode::Char(':')));
        for c in "model catalog/custom".chars() {
            handle_key(&mut app, key(KeyCode::Char(c)));
        }
        let method = handle_key(&mut app, key(KeyCode::Enter)).unwrap();
        send_console_method(&mut app, &mut connection, &method)
            .await
            .unwrap();
        let Method::ConfigGet { request_id, .. } = next_method(&mut peer).await else {
            panic!("selection reads state sequence");
        };
        handle_console_event(
            &mut app,
            &mut connection,
            ConsoleEvent::Parent(Some(Event::ConfigResult {
                request_id,
                result: ConfigResponse::Value {
                    state: state.clone(),
                },
            })),
        )
        .await
        .unwrap();
        let Method::ConfigSet {
            request_id,
            value,
            expected_state_sequence,
            ..
        } = next_method(&mut peer).await
        else {
            panic!("selection uses shared set");
        };
        assert_eq!(value, "catalog/custom");
        assert_eq!(expected_state_sequence, 5);
        let resume = Method::Resume {
            command: protocol::WorkerCommandEnvelope::new(123),
        };
        send_console_method(&mut app, &mut connection, &resume)
            .await
            .unwrap();
        let mut accepted = state;
        accepted.state_sequence = 6;
        accepted.pending = Some(serde_json::json!({"ref": "catalog/custom", "reasoning": null}));
        handle_console_event(
            &mut app,
            &mut connection,
            ConsoleEvent::Parent(Some(Event::ConfigResult {
                request_id,
                result: ConfigResponse::Value {
                    state: accepted.clone(),
                },
            })),
        )
        .await
        .unwrap();
        let Method::ConfigGet { request_id, .. } = next_method(&mut peer).await else {
            panic!("unconfirmed config must not let Resume reach transport");
        };
        assert!(
            app.model_config_blocks_run(),
            "Get reconciliation is still required after acceptance"
        );
        handle_console_event(
            &mut app,
            &mut connection,
            ConsoleEvent::Parent(Some(Event::ConfigResult {
                request_id,
                result: ConfigResponse::Value { state: accepted },
            })),
        )
        .await
        .unwrap();
        send_console_method(&mut app, &mut connection, &resume)
            .await
            .unwrap();
        assert!(matches!(
            next_method(&mut peer).await,
            Method::Resume { .. }
        ));
    }

    // Component coverage: real key routing, App admission, Console transport glue,
    // and Client serialization; only the external socket is replaced.
    #[tokio::test]
    async fn composer_transport_failure_retains_text_and_retries_exact_request_until_ack() {
        for (status, modifiers) in [
            (WorkerStatus::Idle, KeyModifiers::CONTROL),
            (WorkerStatus::Running, KeyModifiers::CONTROL),
            (
                WorkerStatus::Paused,
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
        ] {
            let mut connection = ConsoleConnection {
                client: Client::new(FailOnceSocket {
                    fail_next_send: true,
                }),
                standalone_host: None,
                backend_target: None,
                staged_uploads: HashMap::new(),
                typed_submissions: HashMap::new(),
                active_uploads: 0,
                internal_worker: None,
                poll_internal_worker_first: false,
            };
            let mut app = App::new("test".into());
            app.connected = true;
            app.set_worker_status(status);
            app.input.insert_str("draft");
            let key = KeyEvent::new(KeyCode::Enter, modifiers);
            let first = handle_key(&mut app, key).unwrap();
            assert!(
                handle_key(&mut app, key).is_none(),
                "duplicate before transport"
            );
            send_console_method(&mut app, &mut connection, &first)
                .await
                .unwrap();
            assert_eq!(input_text(&app), "draft");
            let retry = handle_key(&mut app, key).unwrap();
            assert_eq!(
                serde_json::to_value(&retry).unwrap(),
                serde_json::to_value(&first).unwrap()
            );
            send_console_method(&mut app, &mut connection, &retry)
                .await
                .unwrap();
            assert!(handle_key(&mut app, key).is_none(), "duplicate before ACK");
            assert_eq!(input_text(&app), "draft");
            let accepted = match retry {
                Method::Submit {
                    submission_request_id,
                    ..
                } => Event::SubmissionAccepted {
                    outcome: protocol::SubmissionOutcome::Accepted,
                    submission_request_id,
                    submission_id: "accepted".into(),
                    disposition: if status == WorkerStatus::Idle {
                        protocol::SubmissionDisposition::Started
                    } else {
                        protocol::SubmissionDisposition::Queued
                    },
                },
                Method::Notify {
                    notification_request_id,
                    ..
                } => Event::NotificationAccepted {
                    notification_request_id,
                },
                _ => unreachable!(),
            };
            connection.observe_worker_event(&accepted);
            app.handle_worker_event(accepted);
            assert!(app.input.is_empty());
        }
    }

    #[tokio::test]
    async fn attachment_submission_waits_for_authoritative_acceptance_and_can_retry() {
        let file = UploadedFileRef {
            artifact_id: "artifact-1".into(),
            file_name: "notes.txt".into(),
            media_type: "text/plain".into(),
            created_at_ms: 1,
            availability: UploadedFileAvailability::Available,
            byte_len: 5,
            sha256: "a".repeat(64),
            source_entry_id: None,
        };
        let mut connection = ConsoleConnection {
            client: Client::new(FailOnceSocket {
                fail_next_send: true,
            }),
            standalone_host: None,
            backend_target: None,
            staged_uploads: HashMap::new(),
            typed_submissions: HashMap::new(),
            active_uploads: 0,
            internal_worker: None,
            poll_internal_worker_first: false,
        };

        let mut app = App::new("worker".into());
        app.input.insert_str("inspect");
        app.input.insert_uploaded_file(file.clone());

        connection.active_uploads = 1;
        let blocked = app.submit_input().unwrap();
        assert!(!app.input.is_empty());
        send_console_method(&mut app, &mut connection, &blocked)
            .await
            .unwrap();
        assert!(matches!(app.input.submit_segments().as_slice(),
            [Segment::Text { content }, Segment::UploadedFile { file: restored }]
            if content == "inspect" && restored == &file));
        assert!(connection.staged_uploads.is_empty());
        assert!(connection.typed_submissions.is_empty());

        connection.active_uploads = 0;
        let failed = app.submit_input().unwrap();
        send_console_method(&mut app, &mut connection, &failed)
            .await
            .unwrap();
        assert!(matches!(app.input.submit_segments().as_slice(),
            [Segment::Text { content }, Segment::UploadedFile { file: restored }]
            if content == "inspect" && restored == &file));
        assert!(connection.staged_uploads.is_empty());
        assert_eq!(connection.typed_submissions.len(), 1);

        let retry = app.submit_input().unwrap();
        assert_eq!(
            serde_json::to_value(&retry).unwrap(),
            serde_json::to_value(&failed).unwrap()
        );
        send_console_method(&mut app, &mut connection, &retry)
            .await
            .unwrap();
        assert!(!app.input.is_empty());
        assert!(connection.staged_uploads.is_empty());
        assert_eq!(connection.typed_submissions.len(), 1);

        let Method::Submit {
            submission_request_id,
            ..
        } = retry
        else {
            unreachable!()
        };
        let accepted = Event::SubmissionAccepted {
            outcome: protocol::SubmissionOutcome::Accepted,
            submission_request_id,
            submission_id: "accepted".into(),
            disposition: protocol::SubmissionDisposition::Started,
        };
        connection.observe_worker_event(&accepted);
        app.handle_worker_event(accepted);
        assert!(app.input.is_empty());

        connection.observe_worker_event(&Event::UserMessage {
            entry_id: None,
            segments: vec![Segment::text("inspect"), Segment::UploadedFile { file }],
        });
        assert!(connection.staged_uploads.is_empty());
        assert!(connection.typed_submissions.is_empty());
    }

    #[tokio::test]
    async fn running_attachment_submit_failure_restores_draft_without_exiting_console() {
        let file = UploadedFileRef {
            artifact_id: "artifact-queued".into(),
            file_name: "queued.txt".into(),
            media_type: "text/plain".into(),
            created_at_ms: 1,
            availability: UploadedFileAvailability::Available,
            byte_len: 1,
            sha256: "a".repeat(64),
            source_entry_id: None,
        };
        let mut connection = ConsoleConnection {
            client: Client::new(FailOnceSocket {
                fail_next_send: true,
            }),
            standalone_host: None,
            backend_target: None,
            staged_uploads: HashMap::new(),
            typed_submissions: HashMap::new(),
            active_uploads: 0,
            internal_worker: None,
            poll_internal_worker_first: false,
        };
        let mut app = App::new("worker".into());
        app.set_worker_status(WorkerStatus::Running);
        app.input.insert_str("queued inspect");
        app.input.insert_uploaded_file(file.clone());
        let method = app
            .submit_input()
            .expect("running Submit is sent immediately");

        send_console_method(&mut app, &mut connection, &method)
            .await
            .unwrap();

        assert!(matches!(app.input.submit_segments().as_slice(),
            [Segment::Text { content }, Segment::UploadedFile { file: restored }]
            if content == "queued inspect" && restored == &file));
        assert!(connection.staged_uploads.is_empty());
        assert_eq!(connection.typed_submissions.len(), 1);
        assert_eq!(
            serde_json::to_value(app.submit_input().unwrap()).unwrap(),
            serde_json::to_value(&method).unwrap()
        );
    }

    #[test]
    fn typed_retry_late_acceptance_clears_only_the_matching_restored_draft() {
        for changed in [false, true] {
            let mut app = App::new("worker".into());
            app.input
                .insert_uploaded_file(crate::invocation_tests::uploaded_file());
            let method = app.submit_input().unwrap();
            app.restore_unsent_run(&method);
            if changed {
                app.input.insert_str("new edit");
            }
            let before = app.input.submit_segments();
            let Method::Submit {
                submission_request_id,
                ..
            } = method
            else {
                unreachable!()
            };
            app.handle_worker_event(Event::SubmissionAccepted {
                outcome: protocol::SubmissionOutcome::Accepted,
                submission_request_id,
                submission_id: "durable".into(),
                disposition: protocol::SubmissionDisposition::Queued,
            });
            if changed {
                assert_eq!(app.input.submit_segments(), before);
            } else {
                assert!(app.input.is_empty());
            }
        }
    }

    #[test]
    fn single_worker_mouse_capture_avoids_drag_and_all_motion_modes() {
        let mut ansi = String::new();
        Command::write_ansi(&EnableSinglePodMouseCapture, &mut ansi).unwrap();

        assert!(ansi.contains("?1000h"));
        assert!(!ansi.contains("?1002h"));
        assert!(ansi.contains("?1006h"));
        assert!(!ansi.contains("?1003h"));
    }

    #[test]
    fn mouse_drag_updates_selection_state() {
        let mut app = App::new("worker".into());
        app.text_selection.set_history_snapshot(
            HistoryViewport {
                x: 1,
                y: 2,
                width: 20,
                height: 3,
                top_offset: 0,
                total_lines: 1,
            },
            vec![SelectionRow::new("alpha".into(), true)],
        );

        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 2,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
        );
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 4,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
        );
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 4,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
        );

        assert_eq!(app.text_selection.copy_text().as_deref(), Some("lph"));
        assert!(!app.text_selection.active().unwrap().dragging);
    }

    #[test]
    fn esc_clears_selection_without_editing_composer() {
        let mut app = App::new("worker".into());
        app.text_selection.set_history_snapshot(
            HistoryViewport {
                x: 0,
                y: 0,
                width: 10,
                height: 1,
                top_offset: 0,
                total_lines: 1,
            },
            vec![SelectionRow::new("hello".into(), true)],
        );
        assert!(app.text_selection.begin_drag(0, 0));

        assert!(handle_key(&mut app, key(KeyCode::Esc)).is_none());
        assert!(!app.text_selection.has_selection());
        assert!(app.input.is_empty());
    }

    #[test]
    fn copy_selection_writes_osc52_and_clears_selection() {
        let mut app = App::new("worker".into());
        app.text_selection.set_history_snapshot(
            HistoryViewport {
                x: 0,
                y: 0,
                width: 10,
                height: 1,
                top_offset: 0,
                total_lines: 1,
            },
            vec![SelectionRow::new("hello".into(), true)],
        );
        assert!(app.text_selection.begin_drag(0, 0));
        assert!(app.text_selection.update_drag(4, 0));

        let mut out = Vec::new();
        assert!(copy_selection_to_writer(&mut app, &mut out));

        assert_eq!(String::from_utf8(out).unwrap(), "\x1B]52;c;aGVsbG8=\x07");
        assert!(!app.text_selection.has_selection());
        assert!(
            app.current_actionbar_notice(std::time::Instant::now())
                .is_some()
        );
    }

    #[tokio::test]
    async fn animation_tick_wakes_loop_while_running() {
        let (_tx, mut rx) = mpsc::unbounded_channel::<TerminalEventResult>();
        let (_upload_tx, mut upload_rx) = mpsc::unbounded_channel();

        assert!(matches!(
            next_loop_input(
                &mut rx,
                &mut upload_rx,
                true,
                std::future::pending::<Option<u8>>(),
                true,
                std::future::ready(()),
            )
            .await,
            LoopInput::Tick
        ));
    }

    #[tokio::test]
    async fn attachment_upload_completion_wakes_console_loop() {
        let (_terminal_tx, mut terminal_rx) = mpsc::unbounded_channel();
        let (upload_tx, mut upload_rx) = mpsc::unbounded_channel();
        let file = UploadedFileRef {
            artifact_id: "019ca7c8-57b6-7f05-8edf-524147aba7b3".into(),
            file_name: "notes.txt".into(),
            media_type: "text/plain".into(),
            created_at_ms: 1,
            availability: protocol::UploadedFileAvailability::Available,
            byte_len: 1,
            sha256: "a".repeat(64),
            source_entry_id: None,
        };
        upload_tx
            .send(AttachmentUploadResult {
                id: "upload-1".into(),
                result: Ok(file.clone()),
            })
            .unwrap();

        match next_loop_input(
            &mut terminal_rx,
            &mut upload_rx,
            true,
            std::future::pending::<Option<u8>>(),
            false,
            std::future::pending::<()>(),
        )
        .await
        {
            LoopInput::Upload(AttachmentUploadResult {
                id,
                result: Ok(received),
            }) => {
                assert_eq!(id, "upload-1");
                assert_eq!(received, file);
            }
            _ => panic!("expected attachment upload result"),
        }
    }

    #[tokio::test]
    async fn terminal_event_is_selected_before_ready_worker_event() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_upload_tx, mut upload_rx) = mpsc::unbounded_channel();
        tx.send(Ok(TermEvent::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
        ))))
        .unwrap();

        match next_loop_input(
            &mut rx,
            &mut upload_rx,
            true,
            std::future::ready(Some(())),
            false,
            std::future::pending::<()>(),
        )
        .await
        {
            LoopInput::Terminal(Ok(TermEvent::Key(key))) => {
                assert_eq!(key.code, KeyCode::Char('x'));
            }
            _ => panic!("ready terminal input should win over a ready Worker event"),
        }
    }

    #[tokio::test]
    async fn terminal_event_is_preserved_after_worker_event_wins() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_upload_tx, mut upload_rx) = mpsc::unbounded_channel();

        match next_loop_input(
            &mut rx,
            &mut upload_rx,
            true,
            std::future::ready(Some(1_u8)),
            false,
            std::future::pending::<()>(),
        )
        .await
        {
            LoopInput::Worker(Some(1)) => {}
            _ => panic!("expected the first ready Worker event to win before any terminal input"),
        }

        tx.send(Ok(TermEvent::Key(KeyEvent::new(
            KeyCode::Char('y'),
            KeyModifiers::NONE,
        ))))
        .unwrap();

        match next_loop_input(
            &mut rx,
            &mut upload_rx,
            true,
            std::future::ready(Some(2_u8)),
            false,
            std::future::pending::<()>(),
        )
        .await
        {
            LoopInput::Terminal(Ok(TermEvent::Key(key))) => {
                assert_eq!(key.code, KeyCode::Char('y'));
            }
            _ => panic!("queued terminal input should not be lost to subsequent Worker events"),
        }
    }

    #[test]
    fn running_status_still_allows_text_editing() {
        let mut app = App::new("agent".to_string());
        app.set_worker_status(WorkerStatus::Running);

        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)
            )
            .is_none()
        );
        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE)
            )
            .is_none()
        );
        assert!(handle_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)).is_none());
        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE)
            )
            .is_none()
        );

        assert_eq!(
            protocol::Segment::flatten_to_text(&app.input.submit_segments()),
            "abc"
        );
    }

    #[test]
    fn composer_enter_inserts_newline_except_empty_paused_resume() {
        for status in [
            WorkerStatus::Idle,
            WorkerStatus::Running,
            WorkerStatus::Paused,
        ] {
            for text in ["", " \n", "draft"] {
                let mut app = App::new("test".into());
                app.connected = true;
                app.set_worker_status(status);
                app.input.insert_str(text);
                let method = handle_key(&mut app, key(KeyCode::Enter));
                if status == WorkerStatus::Paused && text.trim().is_empty() {
                    assert!(matches!(method, Some(Method::Resume { .. })));
                    assert!(app.input.is_empty());
                } else {
                    assert!(method.is_none());
                    assert_eq!(input_text(&app), format!("{text}\n"));
                }
            }
        }
    }

    #[test]
    fn composer_ctrl_enter_routes_default_and_ctrl_shift_enter_queues_only_active_workers() {
        for status in [
            WorkerStatus::Idle,
            WorkerStatus::Running,
            WorkerStatus::Paused,
        ] {
            for queue in [false, true] {
                let mut app = App::new("test".into());
                app.connected = true;
                app.set_worker_status(status);
                app.input.insert_str("draft");
                let modifiers = if queue {
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                } else {
                    KeyModifiers::CONTROL
                };
                let method = handle_key(&mut app, KeyEvent::new(KeyCode::Enter, modifiers));
                match (status, queue) {
                    (WorkerStatus::Idle, true) => assert!(method.is_none()),
                    (WorkerStatus::Idle, false) | (_, true) => {
                        assert!(matches!(method, Some(Method::Submit { ref input, .. })
                            if Segment::flatten_to_text(input) == "draft"));
                    }
                    _ => assert!(matches!(method, Some(Method::Notify { ref message, .. })
                        if message == "draft")),
                }
                assert_eq!(input_text(&app), "draft", "retain draft until admission");
                assert_eq!(app.queued_input_count(), 0);
            }
        }
    }

    #[test]
    fn composer_send_shortcuts_bypass_completion_selection() {
        for modifiers in [
            KeyModifiers::CONTROL,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ] {
            let mut app = App::new("test".into());
            app.connected = true;
            app.set_worker_status(WorkerStatus::Running);
            app.input.insert_str("@src");
            let _ = app.refresh_completion();
            app.completion.as_mut().unwrap().entries = vec![protocol::CompletionEntry {
                value: "src/main.rs".into(),
                ..Default::default()
            }];
            let method = handle_key(&mut app, KeyEvent::new(KeyCode::Enter, modifiers));
            if modifiers.contains(KeyModifiers::SHIFT) {
                assert!(matches!(method, Some(Method::Submit { ref input, .. })
                    if input == &[Segment::text("@src")]));
            } else {
                assert!(
                    matches!(method, Some(Method::Notify { ref message, .. }) if message == "@src")
                );
            }
            assert_eq!(input_text(&app), "@src");
        }
    }

    #[test]
    fn composer_modified_empty_enter_never_resumes_and_repeat_never_sends() {
        let mut app = App::new("test".into());
        app.connected = true;
        app.set_worker_status(WorkerStatus::Paused);
        for modifiers in [
            KeyModifiers::CONTROL,
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ] {
            assert!(handle_key(&mut app, KeyEvent::new(KeyCode::Enter, modifiers)).is_none());
        }
        assert!(handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)).is_none());
        assert_eq!(input_text(&app), "\n");
        app.input.insert_str("draft");
        for kind in [event::KeyEventKind::Repeat, event::KeyEventKind::Release] {
            let mut key = KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL);
            key.kind = kind;
            assert!(handle_key(&mut app, key).is_none());
        }
        assert_eq!(input_text(&app), "\ndraft");
    }

    #[test]
    fn running_alt_n_sends_explicit_notify_without_implicit_submit_conversion() {
        let mut app = App::new("test".into());
        app.set_worker_status(WorkerStatus::Running);
        for character in "progress".chars() {
            app.insert_char(character);
        }

        let method = handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT),
        );
        assert!(matches!(
            method,
            Some(Method::Notify {
                ref message,
                ..
            }) if message == "progress"
        ));
        assert_eq!(input_text(&app), "progress");
        let Some(Method::Notify {
            notification_request_id,
            ..
        }) = method
        else {
            unreachable!()
        };
        app.handle_worker_event(Event::NotificationAccepted {
            notification_request_id,
        });
        assert!(app.input.is_empty());
    }

    #[test]
    fn pending_queue_shortcuts_send_worker_operations() {
        let mut app = App::new("test".into());
        app.handle_worker_event(Event::PendingSubmissionsChanged {
            pending: protocol::PendingSubmissionsSnapshot {
                outcomes: vec![],
                notification_count: 0,
                notification_previews: vec![],
                head_id: Some("submission-1".into()),
                submissions: vec![protocol::PendingSubmissionSummary {
                    submission_id: "submission-1".into(),
                    preview: None,
                    accepted_at_ms: 1,
                    segment_count: 1,
                    byte_len: 6,
                }],
            },
        });

        let continue_next = handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT),
        );
        assert!(matches!(
            continue_next,
            Some(Method::ContinuePending {
                ref expected_head_id,
            }) if expected_head_id == "submission-1"
        ));
        assert_eq!(app.queued_input_count(), 1);

        let cancel = handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::ALT),
        );
        assert!(matches!(
            cancel,
            Some(Method::CancelPendingSubmission {
                ref submission_id,
            }) if submission_id == "submission-1"
        ));

        let clear = handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::ALT),
        );
        assert!(matches!(
            clear,
            Some(Method::ClearPendingSubmissions {
                ref expected_submission_ids
            }) if expected_submission_ids == &["submission-1"]
        ));
        assert_eq!(app.queued_input_count(), 1);
    }

    #[test]
    fn pause_and_cancel_preserve_authoritative_pending_queue() {
        let mut app = App::new("test".into());
        app.handle_worker_event(Event::PendingSubmissionsChanged {
            pending: protocol::PendingSubmissionsSnapshot {
                outcomes: vec![],
                notification_count: 0,
                notification_previews: vec![],
                head_id: Some("submission-1".into()),
                submissions: vec![protocol::PendingSubmissionSummary {
                    submission_id: "submission-1".into(),
                    preview: None,
                    accepted_at_ms: 1,
                    segment_count: 1,
                    byte_len: 6,
                }],
            },
        });
        app.set_worker_status(WorkerStatus::Running);
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            ),
            Some(Method::Pause { .. })
        ));
        assert_eq!(app.queued_input_count(), 1);

        app.set_worker_status(WorkerStatus::Running);
        assert!(matches!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            ),
            Some(Method::Cancel { .. })
        ));
        assert_eq!(app.queued_input_count(), 1);
    }

    #[test]
    fn ctrl_x_cancels_paused_turn_without_shutdown() {
        let mut app = App::new("agent".to_string());
        app.set_worker_status(WorkerStatus::Paused);

        let cancel = handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        );
        assert!(matches!(cancel, Some(Method::Cancel { .. })));
    }

    #[test]
    fn ctrl_x_requires_confirmation_before_shutdown_while_idle() {
        let mut app = App::new("agent".to_string());
        app.set_worker_status(WorkerStatus::Idle);
        let ctrl_x = || KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);

        assert!(handle_key(&mut app, ctrl_x()).is_none());
        assert!(app.shutdown_confirm.is_some());
        let notice = app
            .current_actionbar_notice(std::time::Instant::now())
            .expect("first Ctrl-X should arm shutdown confirmation");
        assert_eq!(notice.level, ActionbarNoticeLevel::Warn);
        assert_eq!(notice.source, ActionbarNoticeSource::Tui);
        assert!(notice.text.contains("Ctrl-X"));
        assert!(notice.text.contains("shut down the Worker"));
        assert!(!has_alert(&app, "shut down the Worker"));

        assert!(matches!(
            handle_key(&mut app, ctrl_x()),
            Some(Method::Shutdown { .. })
        ));
        assert!(app.shutdown_confirm.is_none());
    }

    #[test]
    fn ctrl_c_and_ctrl_x_confirmations_do_not_authorize_each_other() {
        let mut app = App::new("agent".to_string());
        app.set_worker_status(WorkerStatus::Idle);

        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            )
            .is_none()
        );
        assert!(app.quit_confirm.is_some());
        assert!(app.shutdown_confirm.is_none());

        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            )
            .is_none()
        );
        assert!(!app.quit);
        assert!(app.shutdown_confirm.is_some());
    }

    #[test]
    fn word_navigation_keys_edit_composer() {
        let mut app = App::new("agent".to_string());
        for c in "foo bar".chars() {
            assert!(
                handle_key(
                    &mut app,
                    KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
                )
                .is_none()
            );
        }

        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL)
            )
            .is_none()
        );
        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('_'), KeyModifiers::NONE)
            )
            .is_none()
        );
        assert_eq!(input_text(&app), "foo _bar");

        assert!(handle_key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::ALT)).is_none());
        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE)
            )
            .is_none()
        );
        assert_eq!(input_text(&app), "foo _bar!");

        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL)
            )
            .is_none()
        );
        assert_eq!(input_text(&app), "foo ");
    }

    #[test]
    fn ctrl_w_deletes_word_before_cursor() {
        let mut app = App::new("agent".to_string());
        for c in "foo bar baz".chars() {
            assert!(
                handle_key(
                    &mut app,
                    KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
                )
                .is_none()
            );
        }

        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL)
            )
            .is_none()
        );
        assert_eq!(input_text(&app), "foo bar ");
    }

    #[test]
    fn word_navigation_keys_edit_command_input() {
        let mut app = App::new("agent".to_string());
        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE)
            )
            .is_none()
        );
        for c in "peer alpha beta".chars() {
            assert!(
                handle_key(
                    &mut app,
                    KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
                )
                .is_none()
            );
        }

        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL)
            )
            .is_none()
        );
        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('_'), KeyModifiers::NONE)
            )
            .is_none()
        );
        assert_eq!(app.command_text(), "peer alpha _beta");

        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL)
            )
            .is_none()
        );
        assert_eq!(app.command_text(), "peer alpha beta");
        assert_eq!(input_text(&app), "");
    }

    #[test]
    fn command_mode_enters_with_colon_and_esc_restores_composer() {
        let mut app = App::new("agent".to_string());
        app.insert_char('d');
        app.insert_char('r');
        app.insert_char('a');
        app.insert_char('f');
        app.insert_char('t');
        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE)
            )
            .is_none()
        );
        assert!(!app.is_command_mode());
        assert_eq!(input_text(&app), "draft:");

        app.input.clear();
        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE)
            )
            .is_none()
        );
        assert!(app.is_command_mode());
        for c in "help".chars() {
            assert!(
                handle_key(
                    &mut app,
                    KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
                )
                .is_none()
            );
        }
        assert_eq!(input_text(&app), "");
        assert_eq!(app.command_text(), "help");

        assert!(handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)).is_none());
        assert!(!app.is_command_mode());
        assert_eq!(input_text(&app), "");
    }

    #[test]
    fn command_mode_empty_backspace_restores_composer() {
        let mut app = App::new("agent".to_string());
        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE)
            )
            .is_none()
        );
        assert!(app.is_command_mode());
        assert_eq!(app.command_text(), "");

        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)
            )
            .is_none()
        );
        assert!(!app.is_command_mode());
        assert_eq!(input_text(&app), "");
    }

    #[test]
    fn command_mode_non_empty_backspace_keeps_command_mode() {
        let mut app = App::new("agent".to_string());
        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE)
            )
            .is_none()
        );
        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE)
            )
            .is_none()
        );

        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)
            )
            .is_none()
        );
        assert!(app.is_command_mode());
        assert_eq!(app.command_text(), "");
    }

    #[test]
    fn unknown_command_is_not_sent_as_user_message() {
        let mut app = App::new("agent".to_string());
        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE)
            )
            .is_none()
        );
        for c in "does-not-exist".chars() {
            assert!(
                handle_key(
                    &mut app,
                    KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
                )
                .is_none()
            );
        }

        let method = handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(method.is_none());
        assert!(app.is_command_mode());
        assert_eq!(input_text(&app), "");
        assert_eq!(app.queued_input_count(), 0);
        assert!(app.blocks.iter().any(|block| match block {
            crate::block::Block::Alert { message, .. } => message.contains("Unknown command"),
            _ => false,
        }));
    }

    #[test]
    fn command_enter_dispatches_registry_without_run() {
        let mut app = App::new("agent".to_string());
        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE)
            )
            .is_none()
        );
        for c in "noop".chars() {
            assert!(
                handle_key(
                    &mut app,
                    KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
                )
                .is_none()
            );
        }

        let method = handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(method.is_none());
        assert!(!app.is_command_mode());
        assert_eq!(input_text(&app), "");
        assert!(app.blocks.iter().any(|block| match block {
            crate::block::Block::Alert { message, .. } => message.contains("noop: no action"),
            _ => false,
        }));
    }

    #[test]
    fn compact_command_sends_compact_method_without_run() {
        let mut app = App::new("agent".to_string());
        app.connected = true;
        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE)
            )
            .is_none()
        );
        for c in "compact".chars() {
            assert!(
                handle_key(
                    &mut app,
                    KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
                )
                .is_none()
            );
        }

        let method = handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(method, Some(protocol::Method::Compact { .. })));
        assert!(!app.is_command_mode());
        assert_eq!(input_text(&app), "");
        assert_eq!(app.queued_input_count(), 0);
        assert!(app.blocks.iter().any(|block| match block {
            crate::block::Block::Alert { message, .. } => message.contains("compact requested"),
            _ => false,
        }));
    }

    #[test]
    fn ctrl_c_quit_guard_uses_actionbar_notice_without_transcript_alert() {
        let mut app = App::new("agent".to_string());
        app.set_worker_status(WorkerStatus::Idle);

        let method = handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        );

        assert!(method.is_none());
        assert!(!app.quit);
        let notice = app
            .current_actionbar_notice(std::time::Instant::now())
            .expect("quit guard notice is active");
        assert!(notice.text.contains("Worker keeps running"));
        assert_eq!(notice.level, ActionbarNoticeLevel::Warn);
        assert_eq!(notice.source, ActionbarNoticeSource::Tui);
        assert!(!has_alert(&app, "Worker keeps running"));

        let method = handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        );
        assert!(method.is_none());
        assert!(app.quit);
    }

    #[test]
    fn ctrl_r_requests_rewind_picker_when_idle_or_paused() {
        let mut app = App::new("agent".to_string());
        app.connected = true;
        let idle = handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        );
        assert!(idle.is_none());
        assert!(app.rewind_picker.is_some());
        app.close_rewind_picker();

        app.set_worker_status(WorkerStatus::Paused);
        let paused = handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        );
        assert!(paused.is_none());
        assert!(app.rewind_picker.is_some());
    }

    #[test]
    fn ctrl_r_is_rejected_while_running() {
        let mut app = App::new("agent".to_string());
        app.connected = true;
        app.set_worker_status(WorkerStatus::Running);

        let method = handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        );

        assert!(method.is_none());
        assert!(has_alert(&app, "cannot rewind while the Worker is running"));
    }

    #[test]
    fn rewind_picker_close_returns_to_history_view() {
        let mut app = App::new("agent".to_string());
        app.connected = true;
        assert!(app.rewind_picker.is_none());

        let method = handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        );
        assert!(method.is_none());
        assert!(app.rewind_picker.is_some());

        let method = handle_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        assert!(method.is_none());
        assert!(app.rewind_picker.is_none());
    }

    #[test]
    fn rewind_applied_reseeds_display_and_restores_composer() {
        let mut app = App::new("agent".to_string());
        app.handle_worker_event(Event::Snapshot {
            greeting: test_greeting(),
            session: protocol::SessionSnapshot {
                pending_submissions: protocol::PendingSubmissionsSnapshot::default(),
                entries: vec![],
            },
            state: WorkerStatus::Idle.into(),
            in_flight: Default::default(),
            sub_worker_restore_diagnostics: Vec::new(),
            internal_workers: Vec::new(),
        });
        app.handle_worker_event(Event::RewindApplied {
            session: protocol::SessionSnapshot {
                pending_submissions: protocol::PendingSubmissionsSnapshot::default(),
                entries: vec![],
            },
            input: vec![Segment::Text {
                content: "retry this".into(),
            }],
            summary: protocol::RewindSummary {
                truncated_to_entries: 0,
                discarded_entries: 2,
                tool_side_effect_warning: true,
            },
        });

        assert_eq!(input_text(&app), "retry this");
        assert!(app.rewind_picker.is_none());
        assert!(has_alert(&app, "tool side effects"));
    }

    #[test]
    fn rewind_applied_keeps_non_empty_composer() {
        let mut app = App::new("agent".to_string());
        app.handle_worker_event(Event::Snapshot {
            greeting: test_greeting(),
            session: protocol::SessionSnapshot {
                pending_submissions: protocol::PendingSubmissionsSnapshot::default(),
                entries: vec![],
            },
            state: WorkerStatus::Idle.into(),
            in_flight: Default::default(),
            sub_worker_restore_diagnostics: Vec::new(),
            internal_workers: Vec::new(),
        });
        type_keys(&mut app, "draft");

        app.handle_worker_event(Event::RewindApplied {
            session: protocol::SessionSnapshot {
                pending_submissions: protocol::PendingSubmissionsSnapshot::default(),
                entries: vec![],
            },
            input: vec![Segment::Text {
                content: "retry this".into(),
            }],
            summary: protocol::RewindSummary {
                truncated_to_entries: 0,
                discarded_entries: 2,
                tool_side_effect_warning: false,
            },
        });

        assert_eq!(input_text(&app), "draft");
        assert!(has_alert(
            &app,
            "composer not overwritten because it was not empty"
        ));
    }

    #[test]
    fn rewind_apply_rejects_non_empty_composer_and_paused_status() {
        let mut app = App::new("agent".to_string());
        app.rewind_picker = Some(crate::app::RewindPickerState::new(vec![rewind_target()]));
        type_keys(&mut app, "draft");
        assert!(app.submit_rewind_picker().is_none());
        assert!(has_alert(&app, "composer is not empty"));

        let mut app = App::new("agent".to_string());
        app.rewind_picker = Some(crate::app::RewindPickerState::new(vec![rewind_target()]));
        app.set_worker_status(WorkerStatus::Paused);
        assert!(app.submit_rewind_picker().is_none());
        assert!(has_alert(
            &app,
            "cannot apply rewind while the Worker is paused"
        ));
    }

    #[test]
    fn rewind_picker_draw_does_not_overwrite_history_scroll_state() {
        let mut app = App::new("agent".to_string());
        app.scroll.top_offset = 3;
        app.scroll.turn_starts = vec![0, 5, 9];
        app.scroll.total_lines = 42;
        app.rewind_picker = Some(crate::app::RewindPickerState::new(vec![rewind_target()]));
        let original_top_offset = app.scroll.top_offset;
        let original_turn_starts = app.scroll.turn_starts.clone();
        let original_total_lines = app.scroll.total_lines;

        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        app.close_rewind_picker();

        assert_eq!(app.scroll.top_offset, original_top_offset);
        assert_eq!(app.scroll.turn_starts, original_turn_starts);
        assert_eq!(app.scroll.total_lines, original_total_lines);
    }

    fn rewind_target() -> crate::app::RewindEntry {
        crate::app::RewindEntry {
            entry_id: "user-1".into(),
            preview: "test input".into(),
        }
    }

    fn test_greeting() -> protocol::Greeting {
        protocol::Greeting {
            worker_name: "agent".into(),
            cwd: "/tmp".into(),
            provider: "test".into(),
            model: "test".into(),
            reasoning: None,
            scope_summary: "".into(),
            tools: vec![],
            context_window: 0,
            context_tokens: 0,
            context_usage: None,
        }
    }

    #[test]
    fn command_registry_suggestions_are_available() {
        let mut app = App::new("agent".to_string());
        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE)
            )
            .is_none()
        );
        assert!(
            app.command_suggestions()
                .iter()
                .any(|candidate| candidate.name == "help")
        );
        assert!(
            handle_key(
                &mut app,
                KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)
            )
            .is_none()
        );
        let suggestions = app.command_suggestions();
        assert_eq!(suggestions.len(), 1);
        assert_eq!(suggestions[0].name, "noop");
    }

    #[test]
    fn command_completion_tab_applies_unambiguous_candidate() {
        let mut app = App::new("agent".to_string());
        app.handle_worker_event(Event::InternalWorker {
            worker: protocol::InternalWorkerRef {
                session_id: "child-session".into(),
                name: "subworker-hoge".into(),
                parent_session_id: Some("parent-session".into()),
                kind: protocol::InternalWorkerKind::SubWorker,
            },
            event: Box::new(Event::WorkerState {
                snapshot: WorkerStatus::Running.into(),
            }),
        });
        enter_command_mode(&mut app);
        type_keys(&mut app, "no");

        assert!(handle_key(&mut app, key(KeyCode::Tab)).is_none());

        assert!(app.is_command_mode());
        assert_eq!(app.command_text(), "noop ");
        assert_eq!(app.selected_worker_view().worker_name, "agent");
        assert_eq!(input_text(&app), "");
    }

    #[test]
    fn command_completion_enter_applies_and_executes_unambiguous_candidate() {
        let mut app = App::new("agent".to_string());
        enter_command_mode(&mut app);
        type_keys(&mut app, "no");

        let method = handle_key(&mut app, key(KeyCode::Enter));

        assert!(method.is_none());
        assert!(!app.is_command_mode());
        assert_eq!(input_text(&app), "");
        assert!(has_alert(&app, "noop: no action"));
    }

    #[test]
    fn command_completion_ambiguous_candidate_requires_selection_or_more_input() {
        let mut app = App::new("agent".to_string());
        register_test_command(&mut app, "open", "open", parse_no_args, "open executed");
        register_test_command(
            &mut app,
            "options",
            "options",
            parse_no_args,
            "options executed",
        );
        enter_command_mode(&mut app);
        type_keys(&mut app, "o");

        assert!(handle_key(&mut app, key(KeyCode::Tab)).is_none());
        assert_eq!(app.command_text(), "o");
        assert!(app.is_command_mode());
        assert!(has_alert(&app, "Ambiguous command completion"));

        let before = app.blocks.len();
        let method = handle_key(&mut app, key(KeyCode::Enter));
        assert!(method.is_none());
        assert_eq!(app.command_text(), "o");
        assert!(app.is_command_mode());
        assert!(app.blocks.len() > before);
        assert!(!has_alert(&app, "open executed"));
        assert!(!has_alert(&app, "options executed"));
    }

    #[test]
    fn command_completion_selected_candidate_applies_on_enter() {
        let mut app = App::new("agent".to_string());
        register_test_command(&mut app, "open", "open", parse_no_args, "open executed");
        register_test_command(
            &mut app,
            "options",
            "options",
            parse_no_args,
            "options executed",
        );
        enter_command_mode(&mut app);
        type_keys(&mut app, "o");

        assert!(handle_key(&mut app, key(KeyCode::Down)).is_none());
        let method = handle_key(&mut app, key(KeyCode::Enter));

        assert!(method.is_none());
        assert!(!app.is_command_mode());
        assert!(has_alert(&app, "open executed"));
        assert!(!has_alert(&app, "options executed"));
    }

    #[test]
    fn command_completion_argument_required_keeps_command_mode_after_name_completion() {
        let mut app = App::new("agent".to_string());
        register_test_command(
            &mut app,
            "open",
            "open <path>",
            parse_required_arg,
            "open executed",
        );
        enter_command_mode(&mut app);
        type_keys(&mut app, "op");

        let method = handle_key(&mut app, key(KeyCode::Enter));

        assert!(method.is_none());
        assert!(app.is_command_mode());
        assert_eq!(app.command_text(), "open ");
        assert!(has_alert(&app, "Invalid arguments. Usage: open <path>"));
        assert!(!has_alert(&app, "open executed"));
        assert_eq!(input_text(&app), "");
    }

    #[test]
    fn tab_cycles_main_and_subworker_view_without_changing_composer() {
        let mut app = App::new("agent".to_string());
        type_keys(&mut app, "hello");
        app.handle_worker_event(Event::InternalWorker {
            worker: protocol::InternalWorkerRef {
                session_id: "child-session".into(),
                name: "subworker-hoge".into(),
                parent_session_id: Some("parent-session".into()),
                kind: protocol::InternalWorkerKind::SubWorker,
            },
            event: Box::new(Event::WorkerState {
                snapshot: WorkerStatus::Running.into(),
            }),
        });

        assert!(handle_key(&mut app, key(KeyCode::Tab)).is_none());
        assert_eq!(app.selected_worker_view().worker_name, "subworker-hoge");
        assert_eq!(input_text(&app), "hello");

        assert!(handle_key(&mut app, key(KeyCode::Tab)).is_none());
        assert_eq!(app.selected_worker_view().worker_name, "agent");
        assert_eq!(input_text(&app), "hello");
    }

    #[test]
    fn subworker_view_does_not_redirect_parent_worker_controls() {
        let mut app = App::new("agent".to_string());
        app.set_worker_status(WorkerStatus::Idle);
        app.handle_worker_event(Event::InternalWorker {
            worker: protocol::InternalWorkerRef {
                session_id: "child-session".into(),
                name: "subworker-hoge".into(),
                parent_session_id: Some("parent-session".into()),
                kind: protocol::InternalWorkerKind::SubWorker,
            },
            event: Box::new(Event::WorkerState {
                snapshot: WorkerStatus::Running.into(),
            }),
        });
        handle_key(&mut app, key(KeyCode::Tab));
        assert_eq!(app.selected_worker_view().worker_name, "subworker-hoge");

        let first = handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        );
        let second = handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        );

        assert!(first.is_none());
        assert!(matches!(second, Some(Method::Shutdown { .. })));
        assert_eq!(app.worker_status, WorkerStatus::Idle);
    }

    #[test]
    fn active_composer_completion_takes_tab_priority_over_worker_view_cycle() {
        let mut app = App::new("agent".to_string());
        app.insert_char('@');
        app.insert_char('s');
        let _ = app.refresh_completion();
        app.completion.as_mut().unwrap().entries = vec![protocol::CompletionEntry {
            value: "src/main.rs".into(),
            is_dir: false,
            ..protocol::CompletionEntry::default()
        }];
        app.handle_worker_event(Event::InternalWorker {
            worker: protocol::InternalWorkerRef {
                session_id: "child-session".into(),
                name: "subworker-hoge".into(),
                parent_session_id: Some("parent-session".into()),
                kind: protocol::InternalWorkerKind::SubWorker,
            },
            event: Box::new(Event::WorkerState {
                snapshot: WorkerStatus::Running.into(),
            }),
        });

        let _ = handle_key(&mut app, key(KeyCode::Tab));

        assert_eq!(app.selected_worker_view().worker_name, "agent");
        assert_eq!(input_text(&app), "@src/main.rs");
    }

    #[test]
    fn command_completion_does_not_affect_normal_composer_without_popup() {
        let mut app = App::new("agent".to_string());
        type_keys(&mut app, "hello");

        assert!(handle_key(&mut app, key(KeyCode::Tab)).is_none());

        assert!(!app.is_command_mode());
        assert_eq!(input_text(&app), "hello");
    }

    #[test]
    fn up_at_start_with_empty_history_preserves_draft_without_browsing() {
        let mut app = App::new("agent".to_string());
        type_keys(&mut app, "draft");
        app.move_cursor_start();

        assert!(handle_key(&mut app, key(KeyCode::Up)).is_none());

        assert_eq!(input_text(&app), "draft");
        assert!(!app.input_history_is_browsing());
    }

    #[test]
    fn up_from_empty_composer_recalls_history_and_down_restores_empty_draft() {
        let mut app = App::new("agent".to_string());
        type_keys(&mut app, "first");
        submit_and_accept(&mut app);
        type_keys(&mut app, "second");
        submit_and_accept(&mut app);

        assert_eq!(input_text(&app), "");
        assert!(handle_key(&mut app, key(KeyCode::Up)).is_none());
        assert_eq!(input_text(&app), "second");
        assert!(handle_key(&mut app, key(KeyCode::Up)).is_none());
        assert_eq!(input_text(&app), "first");
        assert!(handle_key(&mut app, key(KeyCode::Down)).is_none());
        assert_eq!(input_text(&app), "second");
        assert!(handle_key(&mut app, key(KeyCode::Down)).is_none());
        assert_eq!(input_text(&app), "");
    }

    #[test]
    fn up_inside_multiline_preserves_existing_cursor_up_behavior() {
        let mut app = App::new("agent".to_string());
        type_keys(&mut app, "ab\ncd");

        assert!(handle_key(&mut app, key(KeyCode::Up)).is_none());
        assert!(handle_key(&mut app, key(KeyCode::Char('X'))).is_none());

        assert_eq!(input_text(&app), "abX\ncd");
    }

    #[test]
    fn up_at_start_of_multiline_recalls_history() {
        let mut app = App::new("agent".to_string());
        type_keys(&mut app, "sent");
        submit_and_accept(&mut app);
        type_keys(&mut app, "draft\nbody");
        app.move_cursor_start();

        assert!(handle_key(&mut app, key(KeyCode::Up)).is_none());

        assert_eq!(input_text(&app), "sent");
    }

    fn enter_command_mode(app: &mut App) {
        assert!(handle_key(app, key(KeyCode::Char(':'))).is_none());
        assert!(app.is_command_mode());
    }

    fn submit_and_accept(app: &mut App) {
        app.connected = true;
        let Some(Method::Submit {
            submission_request_id,
            ..
        }) = handle_key(app, KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL))
        else {
            panic!("Ctrl+Enter should submit idle input");
        };
        app.handle_worker_event(Event::SubmissionAccepted {
            outcome: protocol::SubmissionOutcome::Accepted,
            submission_request_id,
            submission_id: "history-input".into(),
            disposition: protocol::SubmissionDisposition::Started,
        });
    }

    fn type_keys(app: &mut App, text: &str) {
        for c in text.chars() {
            assert!(handle_key(app, key(KeyCode::Char(c))).is_none());
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn has_alert(app: &App, needle: &str) -> bool {
        app.blocks.iter().any(|block| match block {
            crate::block::Block::Alert { message, .. } => message.contains(needle),
            _ => false,
        })
    }

    fn register_test_command(
        app: &mut App,
        name: &'static str,
        usage: &'static str,
        argument_parser: crate::command::ArgumentParser,
        message: &'static str,
    ) {
        app.command_registry.register(crate::command::CommandSpec {
            name,
            aliases: &[],
            usage,
            description: "test command",
            argument_parser,
            can_execute: test_command_available,
            executor: test_command_executor,
        });
        TEST_COMMAND_MESSAGES.with(|messages| messages.borrow_mut().push((name, message)));
    }

    thread_local! {
        static TEST_COMMAND_MESSAGES: std::cell::RefCell<Vec<(&'static str, &'static str)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    fn parse_no_args(
        raw: &str,
    ) -> Result<crate::command::CommandArgs, crate::command::CommandDiagnostic> {
        Ok(crate::command::CommandArgs::parse_whitespace(raw))
    }

    fn parse_required_arg(
        raw: &str,
    ) -> Result<crate::command::CommandArgs, crate::command::CommandDiagnostic> {
        let args = crate::command::CommandArgs::parse_whitespace(raw);
        if args.argv().is_empty() {
            return Err(crate::command::CommandDiagnostic::new(
                "Invalid arguments. Usage: open <path>",
            ));
        }
        Ok(args)
    }

    fn test_command_available(
        _environment: &crate::command::CommandEnvironment,
    ) -> Result<(), crate::command::CommandDiagnostic> {
        Ok(())
    }

    fn test_command_executor(
        invocation: crate::command::CommandInvocation<'_>,
    ) -> crate::command::CommandExecution {
        let message = TEST_COMMAND_MESSAGES
            .with(|messages| {
                messages
                    .borrow()
                    .iter()
                    .find(|(name, _)| *name == invocation.command.name)
                    .map(|(_, message)| *message)
            })
            .unwrap_or("test command executed");
        crate::command::CommandExecution::notice(message)
    }

    fn input_text(app: &App) -> String {
        protocol::Segment::flatten_to_text(&app.input.submit_segments())
    }
}
