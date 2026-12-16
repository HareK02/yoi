use std::error::Error;
use std::io;
use std::time::Duration;

use client::{
    BackendRuntimeListTarget, BackendWorkerRestoreResponse, BackendWorkerRestoreState,
    BackendWorkerSummary, BackendWorkingDirectorySource, WorkerSessionAvailability,
    WorkspaceWorkerSessionResponse, list_backend_stopped_workers, list_backend_workers,
    observe_backend_worker_session, restore_backend_worker,
};
use crossterm::event::{self, Event as TermEvent, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use crate::BackendWorkerPickerIntent;
use crate::backend_workspace_picker::select_backend_workspace;
use crate::console;
use crate::inline_terminal::with_inline_terminal;

const MAX_ROWS: usize = 10;
const VIEWPORT_LINES: u16 = MAX_ROWS as u16 + 4;

#[derive(Debug)]
enum RestoreAttemptError {
    Conflict,
    Unknown(io::Error),
}

#[async_trait::async_trait]
trait BackendWorkerLifecycle {
    async fn restore(
        &self,
        target: &client::BackendRuntimeTarget,
        request: client::BackendWorkerRestoreRequest,
    ) -> Result<BackendWorkerRestoreResponse, RestoreAttemptError>;

    async fn observe(
        &self,
        target: &client::BackendRuntimeTarget,
    ) -> Result<WorkspaceWorkerSessionResponse, io::Error>;
}

struct LiveBackendWorkerLifecycle;

#[async_trait::async_trait]
impl BackendWorkerLifecycle for LiveBackendWorkerLifecycle {
    async fn restore(
        &self,
        target: &client::BackendRuntimeTarget,
        request: client::BackendWorkerRestoreRequest,
    ) -> Result<BackendWorkerRestoreResponse, RestoreAttemptError> {
        restore_backend_worker(target, request)
            .await
            .map_err(|error| {
                if error.is_restore_observation_conflict() {
                    return RestoreAttemptError::Conflict;
                }
                RestoreAttemptError::Unknown(io::Error::other(format!(
                    "failed to restore Backend Worker {}: {error}",
                    target.display_label()
                )))
            })
    }

    async fn observe(
        &self,
        target: &client::BackendRuntimeTarget,
    ) -> Result<WorkspaceWorkerSessionResponse, io::Error> {
        observe_backend_worker_session(target)
            .await
            .map_err(|error| {
                io::Error::other(format!(
                    "failed to observe Worker Session {}: {error}",
                    target.display_label()
                ))
            })
    }
}

pub(crate) async fn run(
    mut target: BackendRuntimeListTarget,
    intent: BackendWorkerPickerIntent,
) -> Result<(), Box<dyn Error>> {
    loop {
        if target.workspace_id().is_none() {
            let workspace_id = select_backend_workspace(&target.base_url)
                .await
                .map_err(|error| io::Error::other(error.to_string()))?
                .ok_or_else(|| io::Error::other("Backend workspace picker cancelled"))?;
            target.select_workspace(workspace_id);
        }
        let mut response = list_backend_workers(&target).await.map_err(|error| {
            io::Error::other(format!(
                "failed to list Backend runtime workers from {}: {error}",
                target.base_url
            ))
        })?;
        if intent == BackendWorkerPickerIntent::Resume {
            response.items.retain(is_resume_candidate);
        }
        if intent.include_stopped() {
            match list_backend_stopped_workers(&target).await {
                Ok(stopped) => {
                    response.items.extend(stopped.items);
                    response.diagnostics.extend(stopped.diagnostics);
                }
                Err(error) => response.diagnostics.push(client::BackendDiagnostic {
                    code: "backend_stopped_workers_list_failed".to_string(),
                    severity: client::BackendDiagnosticSeverity::Error,
                    message: error.to_string(),
                }),
            }
        }
        dedup_workers(&mut response.items);
        if response.items.is_empty() {
            let diagnostics = response
                .diagnostics
                .iter()
                .map(|diagnostic| format!("{}: {}", diagnostic.code, diagnostic.message))
                .collect::<Vec<_>>()
                .join("; ");
            let detail = if diagnostics.is_empty() {
                "no backend diagnostics".to_string()
            } else {
                diagnostics
            };
            eprintln!(
                "Backend returned no runtime workers for workspace {} ({detail}); choose another Workspace",
                response.workspace_id
            );
            target.clear_workspace();
            continue;
        }

        let selected = match pick_worker(target.clone(), response.items)? {
            WorkerPickerResult::SwitchWorkspace => {
                target.clear_workspace();
                continue;
            }
            WorkerPickerResult::Selected(selected) => selected,
        };
        let attach_target = target
            .runtime_target(selected.runtime_id.clone(), selected.worker_id.clone())
            .map_err(|error| io::Error::other(error.to_string()))?;
        let restore_request =
            selected
                .restore_observation_token
                .map(|token| client::BackendWorkerRestoreRequest {
                    expected_observation_token: token,
                    request_id: uuid::Uuid::now_v7().to_string(),
                });
        let attach_target = prepare_selected_worker(
            &LiveBackendWorkerLifecycle,
            attach_target,
            intent,
            restore_request,
            confirm_restore_recovery,
        )
        .await?;
        return console::run_backend_runtime(attach_target).await;
    }
}

async fn prepare_selected_worker(
    lifecycle: &impl BackendWorkerLifecycle,
    mut target: client::BackendRuntimeTarget,
    intent: BackendWorkerPickerIntent,
    restore_request: Option<client::BackendWorkerRestoreRequest>,
    mut confirm_recovery: impl FnMut(&str) -> io::Result<bool>,
) -> Result<client::BackendRuntimeTarget, io::Error> {
    if intent == BackendWorkerPickerIntent::Resume {
        let request = restore_request.ok_or_else(|| {
            io::Error::other("Worker has no current Restore observation; refresh and select again")
        })?;
        loop {
            let unknown = match lifecycle.restore(&target, request.clone()).await {
                Ok(response) if response.result.state == BackendWorkerRestoreState::Accepted => {
                    break;
                }
                Ok(response) => {
                    let error = ensure_restore_accepted(&response).unwrap_err();
                    if response.result.state != BackendWorkerRestoreState::ReconciliationRequired {
                        return Err(error);
                    }
                    error
                }
                Err(RestoreAttemptError::Conflict) => {
                    return Err(io::Error::other(
                        "Restore observation changed; refresh the Worker list and select again. No new Restore was started.",
                    ));
                }
                Err(RestoreAttemptError::Unknown(error)) => error,
            };
            // Refresh is evidence only: GET cannot reconcile a pending Restore.
            // A changed observation must never replace this admitted/unknown tuple.
            let observation = match lifecycle.observe(&target).await {
                Ok(observation) => match observation.observation {
                    WorkerSessionAvailability::LiveProtocol => "live_protocol".into(),
                    WorkerSessionAvailability::RetainedSnapshot { .. } => {
                        "retained_snapshot".into()
                    }
                    WorkerSessionAvailability::Unavailable { reason, message } => format!(
                        "{reason:?}: {}",
                        message.chars().take(512).collect::<String>()
                    ),
                },
                Err(error) => format!("refresh failed: {error}"),
            };
            let detail = format!(
                "Restore outcome unknown/pending: {}. Current observation: {}. Recovery request_id={}, expected_observation_token={}. Retry only this exact request; do not start a new Restore intent.",
                unknown.to_string().chars().take(512).collect::<String>(),
                observation.chars().take(512).collect::<String>(),
                request.request_id,
                request.expected_observation_token,
            );
            // Every subsequent POST requires a new explicit user confirmation.
            let retry = confirm_recovery(&detail).map_err(|error| {
                io::Error::other(format!("{detail}; recovery prompt failed: {error}"))
            })?;
            if !retry {
                return Err(io::Error::other(detail));
            }
        }
        let observation = lifecycle.observe(&target).await?;
        require_live_resume_observation(observation.observation)?;
        return Ok(target);
    }

    let observation = lifecycle.observe(&target).await?;
    apply_worker_session_observation(&mut target, observation.observation)?;
    Ok(target)
}

fn confirm_restore_recovery(detail: &str) -> io::Result<bool> {
    confirm_recovery(
        "Restore needs explicit result recovery",
        "retry the SAME request",
        detail,
    )
}

pub(super) fn confirm_recovery(title: &str, action: &str, detail: &str) -> io::Result<bool> {
    with_inline_terminal(8, |terminal| {
        loop {
            terminal.draw(|frame| {
                let message = vec![
                    Line::from(title),
                    Line::from(format!("Enter: {action}   Esc/Ctrl-C: cancel recovery")),
                    Line::from(detail),
                ];
                frame.render_widget(
                    Paragraph::new(message).wrap(ratatui::widgets::Wrap { trim: false }),
                    frame.area(),
                );
            })?;
            match poll_event()? {
                Some(Action::Submit) => return Ok(true),
                Some(Action::Cancel) => return Ok(false),
                _ => {}
            }
        }
    })
}

fn is_resume_candidate(worker: &BackendWorkerSummary) -> bool {
    worker.availability == protocol::subscription::SubscriptionWorkerAvailability::Observed
        && matches!(
            worker.lifecycle,
            Some(
                protocol::WorkerLifecycleState::NotStarted
                    | protocol::WorkerLifecycleState::Stopped
            )
        )
        && worker.worker_state.is_none()
        && worker.restore_observation_token.is_some()
}

fn ensure_restore_accepted(response: &BackendWorkerRestoreResponse) -> Result<(), io::Error> {
    if response.result.state == BackendWorkerRestoreState::Accepted {
        return Ok(());
    }
    let detail = response
        .result
        .diagnostics
        .iter()
        .take(3)
        .map(|diagnostic| {
            let message = diagnostic.message.chars().take(512).collect::<String>();
            format!("{}: {message}", diagnostic.code)
        })
        .collect::<Vec<_>>()
        .join("; ");
    let detail = if detail.is_empty() {
        "no Backend diagnostics".to_string()
    } else {
        detail
    };
    Err(io::Error::other(format!(
        "Backend Worker restore for {}/{} returned {:?} ({detail})",
        response.runtime_id, response.worker_id, response.result.state
    )))
}

fn require_live_resume_observation(
    observation: WorkerSessionAvailability,
) -> Result<(), io::Error> {
    match observation {
        WorkerSessionAvailability::LiveProtocol => Ok(()),
        WorkerSessionAvailability::RetainedSnapshot { .. } => Err(io::Error::other(
            "Backend Worker restore completed without a live protocol Session; retained history was not opened because resume requires a live Worker",
        )),
        WorkerSessionAvailability::Unavailable { reason, message } => {
            let message = message.chars().take(512).collect::<String>();
            Err(io::Error::other(format!(
                "Backend Worker restore completed without a live protocol Session: {reason:?}: {message}"
            )))
        }
    }
}

fn dedup_workers(workers: &mut Vec<BackendWorkerSummary>) {
    let mut seen = std::collections::HashSet::new();
    workers.retain(|worker| seen.insert((worker.runtime_id.clone(), worker.worker_id.clone())));
}

enum WorkerPickerResult {
    Selected(BackendWorkerSummary),
    SwitchWorkspace,
}

fn apply_worker_session_observation(
    target: &mut client::BackendRuntimeTarget,
    observation: WorkerSessionAvailability,
) -> Result<(), io::Error> {
    match observation {
        WorkerSessionAvailability::LiveProtocol => Ok(()),
        WorkerSessionAvailability::RetainedSnapshot { snapshot, .. } => {
            target.initial_snapshot = Some(snapshot);
            target.initial_notice = Some("read-only retained Session snapshot".to_string());
            Ok(())
        }
        WorkerSessionAvailability::Unavailable { reason, message } => {
            let message = message.chars().take(512).collect::<String>();
            Err(io::Error::other(format!(
                "Backend Worker Session is unavailable: {reason:?}: {message}"
            )))
        }
    }
}

fn pick_worker(
    target: BackendRuntimeListTarget,
    mut workers: Vec<BackendWorkerSummary>,
) -> Result<WorkerPickerResult, Box<dyn Error>> {
    workers.sort_by(|a, b| {
        a.runtime_id
            .cmp(&b.runtime_id)
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.worker_id.cmp(&b.worker_id))
    });
    workers.truncate(MAX_ROWS);

    let mut state = BackendWorkerPickerState::new(target, workers);
    with_inline_terminal(
        VIEWPORT_LINES,
        |terminal| -> Result<_, Box<dyn std::error::Error>> {
            loop {
                terminal.draw(|frame| draw(frame, &state))?;
                match poll_event()? {
                    None => continue,
                    Some(Action::Up) => state.previous(),
                    Some(Action::Down) => state.next(),
                    Some(Action::Submit) => {
                        return Ok(WorkerPickerResult::Selected(
                            state.selected_worker().clone(),
                        ));
                    }
                    Some(Action::SwitchWorkspace) => {
                        return Ok(WorkerPickerResult::SwitchWorkspace);
                    }
                    Some(Action::Cancel) => {
                        return Err(Box::new(io::Error::other(
                            "Backend worker picker cancelled",
                        )));
                    }
                }
            }
        },
    )
}

struct BackendWorkerPickerState {
    target: BackendRuntimeListTarget,
    workers: Vec<BackendWorkerSummary>,
    selected: usize,
}

impl BackendWorkerPickerState {
    fn new(target: BackendRuntimeListTarget, workers: Vec<BackendWorkerSummary>) -> Self {
        Self {
            target,
            workers,
            selected: 0,
        }
    }

    fn next(&mut self) {
        if self.selected + 1 < self.workers.len() {
            self.selected += 1;
        }
    }

    fn previous(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    fn selected_worker(&self) -> &BackendWorkerSummary {
        &self.workers[self.selected]
    }
}

enum Action {
    Up,
    Down,
    Submit,
    SwitchWorkspace,
    Cancel,
}

fn poll_event() -> io::Result<Option<Action>> {
    if !event::poll(Duration::from_millis(100))? {
        return Ok(None);
    }
    match event::read()? {
        TermEvent::Key(k) if k.kind != KeyEventKind::Release => {
            let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
            Ok(match k.code {
                KeyCode::Up => Some(Action::Up),
                KeyCode::Down => Some(Action::Down),
                KeyCode::Char('k') if !ctrl => Some(Action::Up),
                KeyCode::Char('j') if !ctrl => Some(Action::Down),
                KeyCode::Enter => Some(Action::Submit),
                KeyCode::Char('w') if !ctrl => Some(Action::SwitchWorkspace),
                KeyCode::Esc => Some(Action::Cancel),
                KeyCode::Char('c') if ctrl => Some(Action::Cancel),
                _ => None,
            })
        }
        _ => Ok(None),
    }
}

fn draw(frame: &mut Frame<'_>, state: &BackendWorkerPickerState) {
    let area = frame.area();
    let mut constraints: Vec<Constraint> = Vec::with_capacity(state.workers.len() + 3);
    constraints.push(Constraint::Length(1));
    for _ in &state.workers {
        constraints.push(Constraint::Length(1));
    }
    constraints.push(Constraint::Length(1));
    constraints.push(Constraint::Length(1));
    let layout = Layout::vertical(constraints).split(area);

    frame.render_widget(
        Paragraph::new(Line::from(vec![Span::styled(
            picker_title(&state.target),
            Style::default().add_modifier(Modifier::BOLD),
        )])),
        layout[0],
    );

    let column_widths = WorkerColumnWidths::from_workers(&state.workers);
    for (i, worker) in state.workers.iter().enumerate() {
        frame.render_widget(
            Paragraph::new(row_line(worker, &column_widths, i == state.selected)),
            layout[i + 1],
        );
    }

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw("  "),
            Span::styled("[↑/↓]", Style::default().fg(Color::DarkGray)),
            Span::raw(" select   "),
            Span::styled("[enter]", Style::default().fg(Color::Green)),
            Span::raw(" attach   "),
            Span::styled("[w]", Style::default().fg(Color::Cyan)),
            Span::raw(" switch Workspace   "),
            Span::styled("[esc]", Style::default().fg(Color::Yellow)),
            Span::raw(" cancel"),
        ])),
        layout[state.workers.len() + 1],
    );
}

fn picker_title(target: &BackendRuntimeListTarget) -> String {
    let workspace = target
        .workspace_id
        .as_deref()
        .map(short_text)
        .unwrap_or_else(|| "unscoped".to_string());
    let runtime = target
        .runtime_id
        .as_deref()
        .map(short_text)
        .unwrap_or_else(|| "all runtimes".to_string());
    format!("backend workers   workspace: {workspace}   runtime: {runtime}")
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct WorkerColumnWidths {
    identity: usize,
    name: usize,
    state: usize,
}

impl WorkerColumnWidths {
    fn from_workers(workers: &[BackendWorkerSummary]) -> Self {
        workers.iter().fold(Self::default(), |widths, worker| Self {
            identity: widths.identity.max(text_width(&short_worker_id(worker))),
            name: widths.name.max(text_width(worker_name(worker))),
            state: widths.state.max(text_width(&worker_state(worker))),
        })
    }
}

fn row_line(
    worker: &BackendWorkerSummary,
    widths: &WorkerColumnWidths,
    selected: bool,
) -> Line<'static> {
    let marker = if selected { "▶ " } else { "  " };
    let id_style = if selected {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Cyan)
    };
    let name_style = if selected {
        Style::default().fg(Color::White)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    Line::from(vec![
        Span::raw(marker),
        Span::styled(
            pad_column(&short_worker_id(worker), widths.identity),
            id_style,
        ),
        Span::raw("  "),
        Span::styled(pad_column(worker_name(worker), widths.name), name_style),
        Span::raw("  "),
        Span::styled(
            pad_column(&worker_state(worker), widths.state),
            state_style(worker_state_label(worker)),
        ),
        Span::raw("  "),
        Span::styled(
            working_directory_text(worker),
            Style::default().fg(Color::DarkGray),
        ),
    ])
}

fn worker_name(worker: &BackendWorkerSummary) -> &str {
    if !worker.label.is_empty() {
        worker.label.as_str()
    } else if !worker.display_name.is_empty() {
        worker.display_name.as_str()
    } else {
        worker.worker_id.as_str()
    }
}

fn worker_state_label(worker: &BackendWorkerSummary) -> &str {
    use protocol::WorkerLifecycleState;
    if worker.availability != protocol::subscription::SubscriptionWorkerAvailability::Observed {
        return "unknown";
    }
    match worker.lifecycle {
        Some(WorkerLifecycleState::NotStarted) => "not started",
        Some(WorkerLifecycleState::Stopped) => "stopped",
        Some(WorkerLifecycleState::AwaitingRestore) => "awaiting restore",
        Some(WorkerLifecycleState::Creating) => "creating",
        Some(WorkerLifecycleState::Restoring) => "restoring",
        Some(WorkerLifecycleState::Stopping) => "stopping",
        Some(WorkerLifecycleState::RecoveryRequired) => "recovery required",
        None => "unknown",
        Some(WorkerLifecycleState::Active) => {
            match worker.worker_state.as_ref().map(|state| &state.state) {
                Some(protocol::WorkerState::Idle) => "idle",
                Some(protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
                    protocol::WorkerRunState::Paused,
                ))) => "paused",
                Some(protocol::WorkerState::Busy(_)) => "running",
                None => "unknown",
            }
        }
    }
}

fn worker_state(worker: &BackendWorkerSummary) -> String {
    format!("[{}]", worker_state_label(worker))
}

fn text_width(value: &str) -> usize {
    UnicodeWidthStr::width(value)
}

fn pad_column(value: &str, width: usize) -> String {
    format!(
        "{value}{}",
        " ".repeat(width.saturating_sub(text_width(value)))
    )
}

fn state_style(state: &str) -> Style {
    match state {
        "running" | "idle" | "active" => Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD),
        "stopped" | "complete" => Style::default().fg(Color::Yellow),
        "failed" | "error" => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        _ => Style::default().fg(Color::Yellow),
    }
}

fn short_text(text: &str) -> String {
    const MAX: usize = 24;
    let mut chars = text.chars();
    let shortened: String = chars.by_ref().take(MAX).collect();
    if chars.next().is_some() {
        format!("{shortened}…")
    } else {
        shortened
    }
}

fn short_worker_id(worker: &BackendWorkerSummary) -> String {
    worker.resource_key.clone()
}

fn working_directory_text(worker: &BackendWorkerSummary) -> String {
    if worker.workdir_attachments.is_empty() {
        return "wd:—".to_string();
    }
    if worker.workdir_attachments.len() > 1 {
        return format!("wd:{} attachments", worker.workdir_attachments.len());
    }
    let attachment = &worker.workdir_attachments[0];
    let directory = &attachment.working_directory;
    let (source_label, permission_label) = match &directory.source {
        BackendWorkingDirectorySource::Repository { repository_key } => {
            (repository_key.as_str(), String::new())
        }
        BackendWorkingDirectorySource::WorkspaceConfig { .. } => {
            // Logical config access is not host filesystem or COMMAND authority.
            let permissions = &attachment.effective_permissions;
            let mut categories = Vec::new();
            if permissions.read {
                categories.push("READ");
            }
            if permissions.write {
                categories.push("EDIT");
            }
            ("workspace-config", format!("・{}", categories.join("・")))
        }
        BackendWorkingDirectorySource::ExternalGrant { .. } => {
            let permissions = &attachment.effective_permissions;
            let mut categories = Vec::new();
            if permissions.read {
                categories.push("READ");
            }
            if permissions.write {
                categories.push("WRITE");
            }
            if permissions.command {
                categories.push("COMMAND");
            }
            ("external", format!("・{}", categories.join("・")))
        }
    };
    let label = directory.display_name.as_deref().unwrap_or(source_label);
    format!(
        "wd:{}:{}{}・{}",
        attachment.alias, label, permission_label, directory.working_directory_id
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use client::{
        BackendDiagnostic, BackendDiagnosticSeverity, BackendWorkerImplementationSummary,
        BackendWorkerRestoreResult, BackendWorkerWorkspaceSummary,
    };

    fn worker(runtime_id: &str, worker_id: &str, profile: Option<&str>) -> BackendWorkerSummary {
        BackendWorkerSummary {
            removal: None,
            restore_observation_token: Some("observed-worker-state".into()),
            runtime_id: runtime_id.to_string(),
            worker_id: worker_id.to_string(),
            resource_key: "W-1".to_string(),
            host_id: "host".to_string(),
            label: "label".to_string(),
            display_name: "label".to_string(),
            singleton_key: None,
            tags: Vec::new(),
            profile: profile.map(str::to_string),
            workspace: BackendWorkerWorkspaceSummary {
                visibility: "workspace".to_string(),
                identity: "ws".to_string(),
                workspace_id: Some("ws".to_string()),
            },
            state: "idle".to_string(),
            availability: protocol::subscription::SubscriptionWorkerAvailability::Observed,
            lifecycle: Some(protocol::WorkerLifecycleState::Active),
            worker_state: Some(protocol::WorkerStateSnapshot {
                flow: protocol::WorkerFlowObservation::Unavailable,
                state_sequence: 0,
                state: protocol::WorkerState::Busy(protocol::WorkerBusyState::Run(
                    protocol::WorkerRunState::Running,
                )),
                last_command_id: 0,
                last_finished_submission_request_id: None,
            }),
            last_seen_at: None,
            pinned: false,
            retention_state: String::new(),
            implementation: BackendWorkerImplementationSummary {
                kind: "embedded".to_string(),
                display_hint: "embedded".to_string(),
            },
            workdir_attachments: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    fn row_text(worker: &BackendWorkerSummary, widths: &WorkerColumnWidths) -> String {
        row_line(worker, widths, false)
            .spans
            .into_iter()
            .map(|span| span.content)
            .collect()
    }

    fn display_column(text: &str, value: &str) -> usize {
        let byte_offset = text.find(value).expect("value in rendered row");
        text_width(&text[..byte_offset])
    }

    fn restore_response(state: BackendWorkerRestoreState) -> BackendWorkerRestoreResponse {
        BackendWorkerRestoreResponse {
            workspace_id: "workspace-a".to_string(),
            runtime_id: "runtime-a".to_string(),
            worker_id: "worker-a".to_string(),
            result: BackendWorkerRestoreResult {
                startup: None,
                control_explanation: None,
                control: None,
                state,
                worker: None,
                diagnostics: Vec::new(),
            },
        }
    }

    struct FakeBackendWorkerLifecycle {
        restore_response: BackendWorkerRestoreResponse,
        observation: WorkspaceWorkerSessionResponse,
        calls: std::sync::Mutex<Vec<&'static str>>,
    }

    #[async_trait::async_trait]
    impl BackendWorkerLifecycle for FakeBackendWorkerLifecycle {
        async fn restore(
            &self,
            _target: &client::BackendRuntimeTarget,
            _request: client::BackendWorkerRestoreRequest,
        ) -> Result<BackendWorkerRestoreResponse, RestoreAttemptError> {
            self.calls.lock().unwrap().push("restore");
            Ok(self.restore_response.clone())
        }

        async fn observe(
            &self,
            _target: &client::BackendRuntimeTarget,
        ) -> Result<WorkspaceWorkerSessionResponse, io::Error> {
            self.calls.lock().unwrap().push("observe");
            Ok(self.observation.clone())
        }
    }

    fn session_observation(observation: serde_json::Value) -> WorkspaceWorkerSessionResponse {
        let mut value = serde_json::json!({
            "subject": {
                "kind": "runtime_worker",
                "runtime_id": "runtime-a",
                "worker_id": "worker-a"
            }
        });
        value.as_object_mut().unwrap().extend(
            observation
                .as_object()
                .expect("observation must be an object")
                .clone(),
        );
        serde_json::from_value(value).unwrap()
    }

    // Exercise the existing picker flow against real Runtime admission, not a
    // fake request -> operation-ID association. Only execution and transport are
    // faked; Runtime owns the pending operation and receipt reconciliation.
    #[derive(Default)]
    struct PendingRuntimeBackend {
        operations: std::sync::Mutex<Vec<worker_runtime::execution::WorkerLifecycleOperationId>>,
        owners: std::sync::Mutex<
            std::collections::HashMap<
                worker_runtime::execution::WorkerLifecycleOperationId,
                worker_runtime::identity::WorkerRef,
            >,
        >,
    }

    impl worker_runtime::execution::WorkerExecutionBackend for PendingRuntimeBackend {
        fn backend_id(&self) -> &str {
            "tui-recovery-test"
        }

        fn spawn_worker(
            &self,
            _: worker_runtime::execution::WorkerExecutionSpawnRequest,
        ) -> worker_runtime::execution::WorkerExecutionSpawnResult {
            worker_runtime::execution::WorkerExecutionSpawnResult::connected(
                protocol::WorkerStateSnapshot {
                    flow: protocol::WorkerFlowObservation::Unavailable,
                    state_sequence: 0,
                    last_command_id: 0,
                    last_finished_submission_request_id: None,
                    state: protocol::WorkerState::Idle,
                },
                Vec::new(),
            )
        }

        fn restore_recovery_disposition(
            &self,
            operation_id: worker_runtime::execution::WorkerLifecycleOperationId,
            worker_ref: &worker_runtime::identity::WorkerRef,
        ) -> Option<worker_runtime::execution::RestoreRecoveryDisposition> {
            use worker_runtime::execution::RestoreRecoveryDisposition as D;
            Some(
                if self.owners.lock().unwrap().get(&operation_id) == Some(worker_ref) {
                    D::Continue
                } else {
                    D::Absent
                },
            )
        }

        fn restore_worker(
            &self,
            request: worker_runtime::execution::WorkerExecutionRestoreRequest,
        ) -> worker_runtime::execution::WorkerExecutionSpawnResult {
            use worker_runtime::execution::*;
            let mut operations = self.operations.lock().unwrap();
            operations.push(request.operation_id);
            self.owners
                .lock()
                .unwrap()
                .insert(request.operation_id, request.worker_ref.clone());
            if operations.len() == 1 {
                WorkerExecutionSpawnResult::ReconciliationRequired {
                    result: WorkerExecutionResult::errored(
                        WorkerExecutionOperation::Restore,
                        "unknown execution acknowledgement",
                    ),
                    worker_state: None,
                    workdir_attachments: Vec::new(),
                }
            } else {
                WorkerExecutionSpawnResult::connected(
                    protocol::WorkerStateSnapshot {
                        flow: protocol::WorkerFlowObservation::Unavailable,
                        state_sequence: 0,
                        last_command_id: 0,
                        last_finished_submission_request_id: None,
                        state: protocol::WorkerState::Idle,
                    },
                    Vec::new(),
                )
            }
        }

        fn stop_worker_operation(
            &self,
            request: worker_runtime::execution::WorkerExecutionStopRequest,
        ) -> worker_runtime::execution::WorkerExecutionResult {
            use worker_runtime::execution::*;
            let mut result = WorkerExecutionResult::accepted(WorkerExecutionOperation::Stop);
            result.execution_id = Some("00000000-0000-4000-8000-000000000001".parse().unwrap());
            result.termination = Some(WorkerExecutionTermination {
                scope: WorkerExecutionTerminationScope::Controller,
                worker_ref: request.worker_ref,
                stop_operation_id: request.operation_id,
                execution_id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
                shutdown_command_id: Some(1),
                submissions: Vec::new(),
                feature_failures: Vec::new(),
            });
            result
        }

        fn dispatch_input(
            &self,
            _: &worker_runtime::identity::WorkerRef,
            _: worker_runtime::interaction::WorkerInput,
        ) -> worker_runtime::execution::WorkerExecutionResult {
            panic!("Restore must not dispatch input")
        }
    }

    struct RuntimeRecoveryLifecycle {
        runtime: worker_runtime::Runtime,
        worker: worker_runtime::identity::WorkerRef,
        lose_first_reply: bool,
        requests: std::sync::Mutex<
            Vec<(
                client::BackendRuntimeTarget,
                client::BackendWorkerRestoreRequest,
            )>,
        >,
        observations: std::sync::Mutex<usize>,
    }

    #[async_trait::async_trait]
    impl BackendWorkerLifecycle for RuntimeRecoveryLifecycle {
        async fn restore(
            &self,
            target: &client::BackendRuntimeTarget,
            request: client::BackendWorkerRestoreRequest,
        ) -> Result<BackendWorkerRestoreResponse, RestoreAttemptError> {
            self.requests
                .lock()
                .unwrap()
                .push((target.clone(), request.clone()));
            assert_eq!(target.worker_id, self.worker.worker_id.to_string());
            let result = self
                .runtime
                .restore_worker_operation(
                    &self.worker,
                    serde_json::from_value(serde_json::to_value(request).unwrap()).unwrap(),
                )
                .map_err(|error| match error {
                    worker_runtime::error::RuntimeError::RestoreObservationConflict { .. }
                    | worker_runtime::error::RuntimeError::RestoreObservationStale { .. } => {
                        RestoreAttemptError::Conflict
                    }
                    error => RestoreAttemptError::Unknown(io::Error::other(error.to_string())),
                })?;
            if self.lose_first_reply && self.requests.lock().unwrap().len() == 1 {
                return Err(RestoreAttemptError::Unknown(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "reply lost after admission",
                )));
            }
            let mut response = restore_response(result.state);
            response.runtime_id = target.runtime_id.clone();
            response.worker_id = target.worker_id.clone();
            Ok(response)
        }

        async fn observe(
            &self,
            _: &client::BackendRuntimeTarget,
        ) -> Result<WorkspaceWorkerSessionResponse, io::Error> {
            *self.observations.lock().unwrap() += 1;
            Ok(session_observation(
                serde_json::json!({"availability": "live_protocol"}),
            ))
        }
    }

    fn pending_runtime_lifecycle(
        lose_first_reply: bool,
    ) -> (
        RuntimeRecoveryLifecycle,
        std::sync::Arc<PendingRuntimeBackend>,
        client::BackendRuntimeTarget,
        client::BackendWorkerRestoreRequest,
    ) {
        use worker_runtime::catalog::*;
        let backend = std::sync::Arc::new(PendingRuntimeBackend::default());
        let runtime =
            worker_runtime::Runtime::with_execution_backend(Default::default(), backend.clone())
                .unwrap();
        let archive = worker_runtime::profile_archive::ProfileSourceArchive::build(
            worker_runtime::profile_archive::ProfileSourceArchiveInput {
                id: "tui-recovery-profile".into(),
                entrypoints: std::collections::BTreeMap::from([(
                    "builtin:coder".into(),
                    "coder.dcdl".into(),
                )]),
                imports: Default::default(),
                sources: std::collections::BTreeMap::from([("coder.dcdl".into(), "{}".into())]),
            },
        )
        .unwrap();
        let worker = runtime
            .create_worker(CreateWorkerRequest {
                worker_id: protocol::WorkerId::now_v7(),
                plugin_execution: None,
                create_fingerprint: "tui-recovery-create".into(),
                profile: ProfileSelector::Builtin("builtin:coder".into()),
                display_name: None,
                profile_source: ProfileSourceArchiveSource::Embedded { archive },
                config_bundle: None,
                initial_input: None,
                workdir_attachment_requests: Vec::new(),
                workdir_attachments: Vec::new(),
                worker_observation_enabled: false,
                worker_observation_grants: Vec::new(),
                workspace_api: None,
                memory_settings: None,
                feature_initialization: Default::default(),
                backend_job: None,
            })
            .unwrap();
        runtime.stop_worker(&worker.worker_ref, None).unwrap();
        let request = client::BackendWorkerRestoreRequest {
            expected_observation_token: runtime
                .worker_detail(&worker.worker_ref)
                .unwrap()
                .restore_observation_token
                .unwrap(),
            request_id: "tui-original-request".into(),
        };
        let target = client::BackendRuntimeTarget::new(
            "http://127.0.0.1:3000",
            "workspace-a",
            "runtime-a",
            worker.worker_id.to_string(),
        );
        (
            RuntimeRecoveryLifecycle {
                runtime,
                worker: worker.worker_ref,
                lose_first_reply,
                requests: Default::default(),
                observations: Default::default(),
            },
            backend,
            target,
            request,
        )
    }

    #[tokio::test]
    async fn resume_explicit_transport_and_pending_retries_preserve_tuple_and_runtime_operation() {
        for lost_reply in [true, false] {
            let (lifecycle, backend, target, request) = pending_runtime_lifecycle(lost_reply);
            let mut confirmations = 0;
            let prepared = prepare_selected_worker(
                &lifecycle,
                target.clone(),
                BackendWorkerPickerIntent::Resume,
                Some(request.clone()),
                |detail| {
                    confirmations += 1;
                    assert_eq!(
                        backend.operations.lock().unwrap().len(),
                        1,
                        "no POST before explicit retry confirmation"
                    );
                    assert!(detail.contains(&format!("request_id={}", request.request_id)));
                    assert!(detail.contains(&format!(
                        "expected_observation_token={}",
                        request.expected_observation_token
                    )));
                    assert_ne!(
                        lifecycle
                            .runtime
                            .worker_detail(&lifecycle.worker)
                            .unwrap()
                            .restore_observation_token
                            .as_ref(),
                        Some(&request.expected_observation_token),
                        "fresh observation must not replace recovery tuple"
                    );
                    Ok(true)
                },
            )
            .await
            .unwrap();
            assert_eq!(prepared, target);
            assert_eq!(confirmations, 1);
            assert_eq!(
                lifecycle.requests.lock().unwrap().as_slice(),
                &[(target.clone(), request.clone()), (target, request)]
            );
            let operations = backend.operations.lock().unwrap();
            assert_eq!(operations.len(), 2);
            assert_eq!(
                operations[0], operations[1],
                "Runtime pending lifecycle operation must not be replaced"
            );
            assert_eq!(
                *lifecycle.observations.lock().unwrap(),
                2,
                "GET after uncertainty and after acceptance"
            );
        }
    }

    #[tokio::test]
    async fn resume_cancelled_unknown_recovery_has_no_automatic_retry_and_reports_original_identity()
     {
        let (lifecycle, backend, target, request) = pending_runtime_lifecycle(true);
        let error = prepare_selected_worker(
            &lifecycle,
            target,
            BackendWorkerPickerIntent::Resume,
            Some(request.clone()),
            |_| Ok(false),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains(&request.request_id));
        assert!(error.contains(&request.expected_observation_token));
        assert_eq!(backend.operations.lock().unwrap().len(), 1);
        assert_eq!(lifecycle.requests.lock().unwrap().len(), 1);
        assert_eq!(*lifecycle.observations.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn resume_stale_conflict_never_offers_same_intent_retry() {
        let (lifecycle, backend, target, mut request) = pending_runtime_lifecycle(false);
        request.expected_observation_token = "stale-token".into();
        let error = prepare_selected_worker(
            &lifecycle,
            target,
            BackendWorkerPickerIntent::Resume,
            Some(request),
            |_| panic!("stale conflict must not offer unknown-result retry"),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("refresh the Worker list"));
        assert!(backend.operations.lock().unwrap().is_empty());
        assert_eq!(*lifecycle.observations.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn resume_restores_before_requiring_live_observation() {
        let lifecycle = FakeBackendWorkerLifecycle {
            restore_response: restore_response(BackendWorkerRestoreState::Accepted),
            observation: session_observation(serde_json::json!({
                "availability": "live_protocol"
            })),
            calls: std::sync::Mutex::new(Vec::new()),
        };
        let target = client::BackendRuntimeTarget::new(
            "http://127.0.0.1:3000",
            "workspace-a",
            "runtime-a",
            "worker-a",
        );

        let prepared = prepare_selected_worker(
            &lifecycle,
            target,
            BackendWorkerPickerIntent::Resume,
            Some(client::BackendWorkerRestoreRequest {
                expected_observation_token: "observed-worker-state".into(),
                request_id: "resume-operation".into(),
            }),
            |_| Ok(false),
        )
        .await
        .unwrap();

        assert_eq!(*lifecycle.calls.lock().unwrap(), ["restore", "observe"]);
        assert!(prepared.initial_snapshot.is_none());
    }

    #[tokio::test]
    async fn settled_nonaccepted_resume_does_not_retry_observe_or_open_retained_state() {
        for state in [
            BackendWorkerRestoreState::Rejected,
            BackendWorkerRestoreState::RolledBack,
            BackendWorkerRestoreState::Superseded,
        ] {
            let lifecycle = FakeBackendWorkerLifecycle {
                restore_response: restore_response(state),
                observation: session_observation(serde_json::json!({
                    "availability": "unavailable",
                    "reason": "retention_missing",
                    "message": "must not be opened"
                })),
                calls: std::sync::Mutex::new(Vec::new()),
            };
            let target = client::BackendRuntimeTarget::new(
                "http://127.0.0.1:3000",
                "workspace-a",
                "runtime-a",
                "worker-a",
            );

            let error = prepare_selected_worker(
                &lifecycle,
                target,
                BackendWorkerPickerIntent::Resume,
                Some(client::BackendWorkerRestoreRequest {
                    expected_observation_token: "observed-worker-state".into(),
                    request_id: "resume-operation".into(),
                }),
                |_| panic!("settled nonaccepted restore must not offer recovery retry"),
            )
            .await
            .unwrap_err()
            .to_string();

            assert!(error.contains(&format!("{state:?}")));
            assert_eq!(*lifecycle.calls.lock().unwrap(), ["restore"]);
        }
    }

    #[test]
    fn resume_candidates_have_no_current_worker_state() {
        let live = worker("runtime-a", "worker-live", None);
        let mut stopped = worker("runtime-a", "worker-stopped", None);
        stopped.state = "stopped".to_string();
        stopped.lifecycle = Some(protocol::WorkerLifecycleState::Stopped);
        stopped.worker_state = None;
        let mut unknown = worker("runtime-a", "worker-unknown", None);
        unknown.worker_state = None;

        assert!(!is_resume_candidate(&live));
        assert!(is_resume_candidate(&stopped));
        assert!(!is_resume_candidate(&unknown));
    }

    #[test]
    fn picker_uses_canonical_lifecycle_not_last_status_or_operation_snapshot() {
        use protocol::WorkerLifecycleState;
        for (lifecycle, label, resumable) in [
            (WorkerLifecycleState::NotStarted, "not started", true),
            (WorkerLifecycleState::Stopped, "stopped", true),
            (
                WorkerLifecycleState::AwaitingRestore,
                "awaiting restore",
                false,
            ),
            (WorkerLifecycleState::Creating, "creating", false),
            (WorkerLifecycleState::Restoring, "restoring", false),
            (WorkerLifecycleState::Stopping, "stopping", false),
            (
                WorkerLifecycleState::RecoveryRequired,
                "recovery required",
                false,
            ),
        ] {
            let mut item = worker("runtime-a", "worker-a", None);
            item.state = "stopped".into();
            item.lifecycle = Some(lifecycle);
            // Operation-owned snapshots are not current Active observations.
            assert_eq!(worker_state_label(&item), label);
            item.worker_state = None;
            assert_eq!(is_resume_candidate(&item), resumable);
            item.availability = protocol::subscription::SubscriptionWorkerAvailability::Unavailable;
            assert_eq!(worker_state_label(&item), "unknown");
            assert!(!is_resume_candidate(&item));
        }
        let mut missing = worker("runtime-a", "worker-a", None);
        missing.state = "stopped".into();
        missing.lifecycle = None;
        missing.worker_state = None;
        assert_eq!(worker_state_label(&missing), "unknown");
        assert!(!is_resume_candidate(&missing));
    }

    #[test]
    fn backend_resume_requires_an_accepted_restore_result() {
        assert!(
            ensure_restore_accepted(&restore_response(BackendWorkerRestoreState::Accepted)).is_ok()
        );
        for state in [
            BackendWorkerRestoreState::Rejected,
            BackendWorkerRestoreState::RolledBack,
            BackendWorkerRestoreState::Superseded,
            BackendWorkerRestoreState::ReconciliationRequired,
        ] {
            let mut response = restore_response(state);
            response.result.diagnostics.push(BackendDiagnostic {
                code: "restore_failed".to_string(),
                severity: BackendDiagnosticSeverity::Error,
                message: "bounded reason".to_string(),
            });
            let error = ensure_restore_accepted(&response).unwrap_err().to_string();
            assert!(error.contains("restore_failed: bounded reason"));
        }
    }

    #[test]
    fn backend_resume_requires_live_protocol_after_restore() {
        assert!(require_live_resume_observation(WorkerSessionAvailability::LiveProtocol).is_ok());

        let retained =
            require_live_resume_observation(WorkerSessionAvailability::RetainedSnapshot {
                identity: client::RetainedSessionIdentity {
                    session_id: "session-a".to_string(),
                    segment_id: "segment-a".to_string(),
                    entry_count: 1,
                },
                snapshot: protocol::SessionSnapshot {
                    pending_submissions: protocol::PendingSubmissionsSnapshot::default(),
                    entries: Vec::new(),
                },
            })
            .unwrap_err()
            .to_string();
        assert!(retained.contains("resume requires a live Worker"));

        let unavailable = require_live_resume_observation(WorkerSessionAvailability::Unavailable {
            reason: client::WorkerSessionUnavailableReason::RetentionMissing,
            message: "retained state missing".to_string(),
        })
        .unwrap_err()
        .to_string();
        assert!(unavailable.contains("RetentionMissing"));
        assert!(unavailable.contains("retained state missing"));
    }

    #[test]
    fn authoritative_observation_opens_only_live_or_retained_sessions() {
        let mut live = client::BackendRuntimeTarget::new(
            "http://127.0.0.1:3000",
            "workspace-a",
            "runtime-a",
            "worker-a",
        );
        apply_worker_session_observation(&mut live, WorkerSessionAvailability::LiveProtocol)
            .unwrap();
        assert!(live.initial_snapshot.is_none());

        let snapshot = protocol::SessionSnapshot {
            pending_submissions: protocol::PendingSubmissionsSnapshot::default(),
            entries: Vec::new(),
        };
        let mut retained = live.clone();
        apply_worker_session_observation(
            &mut retained,
            WorkerSessionAvailability::RetainedSnapshot {
                identity: client::RetainedSessionIdentity {
                    session_id: "session-a".to_string(),
                    segment_id: "segment-a".to_string(),
                    entry_count: 0,
                },
                snapshot: snapshot.clone(),
            },
        )
        .unwrap();
        assert_eq!(retained.initial_snapshot, Some(snapshot));
        assert!(retained.initial_notice.unwrap().contains("read-only"));

        let mut unavailable = live;
        let error = apply_worker_session_observation(
            &mut unavailable,
            WorkerSessionAvailability::Unavailable {
                reason: client::WorkerSessionUnavailableReason::RetentionMissing,
                message: "retention expired".to_string(),
            },
        )
        .unwrap_err()
        .to_string();
        assert!(unavailable.initial_snapshot.is_none());
        assert!(unavailable.initial_notice.is_none());
        assert!(error.contains("RetentionMissing"));
        assert!(error.contains("retention expired"));
    }

    #[test]
    fn worker_row_orders_and_simplifies_columns() {
        let mut worker = worker("runtime-a", "worker-b", Some("builtin:coder"));
        worker.resource_key = "W-90".to_string();
        worker.display_name = "Coder".to_string();
        worker.label = "Coder · T-585".to_string();
        worker.state = "stopped".to_string();
        worker.lifecycle = Some(protocol::WorkerLifecycleState::Stopped);
        worker.worker_state = None;
        worker.workdir_attachments = vec![
            serde_json::from_value(serde_json::json!({
                "alias": "checkout",
                "effective_permissions": {"read": true, "write": true, "command": true},
                "working_directory": {
                    "working_directory_id": "001a06a9f0202000000",
                    "display_name": "Checkout",
                    "source": {"kind": "repository", "repository_key": "main"},
                    "materializer_kind": "runtime_git_clone",
                    "status": "active",
                    "cleanliness": "clean"
                }
            }))
            .unwrap(),
        ];
        let widths = WorkerColumnWidths::from_workers(std::slice::from_ref(&worker));
        let text = row_text(&worker, &widths);

        assert_eq!(
            text,
            "  W-90  Coder · T-585  [stopped]  wd:checkout:Checkout・001a06a9f0202000000"
        );
        assert!(!text.contains("profile:"));
        assert!(!text.contains("active clean"));
    }

    #[test]
    fn logical_config_attachment_labels_editability_without_command_or_host_path() {
        for (access, write, expected) in [
            ("read_only", false, "READ"),
            ("read_write", true, "READ・EDIT"),
        ] {
            let mut worker = worker("runtime-a", "worker-b", None);
            worker.workdir_attachments = vec![serde_json::from_value(serde_json::json!({
                "alias": "workspace-config",
                "effective_permissions": {"read": true, "write": write, "command": false},
                "working_directory": {
                    "working_directory_id": "logical-config-1",
                    "display_name": "Workspace configuration",
                    "source": {"kind": "workspace_config", "access": access,
                        "content_path": "/workspace-config", "purpose": "Workspace configuration"},
                    "materializer_kind": "logical_workspace_config",
                    "status": "active"
                }
            })).unwrap()];
            let text = working_directory_text(&worker);
            assert_eq!(
                text,
                format!(
                    "wd:workspace-config:Workspace configuration・{expected}・logical-config-1"
                )
            );
            assert!(!text.contains("COMMAND"));
            assert!(!text.contains("/workspace-config"));
        }
    }

    #[test]
    fn worker_rows_align_identity_name_state_and_workdir_columns() {
        let mut short = worker("runtime-a", "worker-a", None);
        short.resource_key = "W-2".to_string();
        short.label = "Coder".to_string();
        short.display_name = short.label.clone();
        short.state = "idle".to_string();
        short.worker_state = Some(protocol::WorkerStateSnapshot {
            flow: protocol::WorkerFlowObservation::Unavailable,
            state_sequence: 0,
            state: protocol::WorkerState::Idle,
            last_command_id: 0,
            last_finished_submission_request_id: None,
        });

        let mut long = worker("runtime-a", "worker-b", None);
        long.resource_key = "W-100".to_string();
        long.label = "Longer worker · T-9".to_string();
        long.display_name = long.label.clone();
        long.state = "stopped".to_string();
        long.lifecycle = Some(protocol::WorkerLifecycleState::Stopped);
        long.worker_state = None;

        for worker in [&mut short, &mut long] {
            worker.workdir_attachments = vec![
                serde_json::from_value(serde_json::json!({
                    "alias": "checkout",
                    "effective_permissions": {"read": true, "write": true, "command": true},
                    "working_directory": {
                        "working_directory_id": "workdir-1",
                        "source": {"kind": "repository", "repository_key": "main"},
                        "materializer_kind": "runtime_git_clone",
                        "status": "active"
                    }
                }))
                .unwrap(),
            ];
        }

        let workers = vec![short, long];
        let widths = WorkerColumnWidths::from_workers(&workers);
        let first = row_text(&workers[0], &widths);
        let second = row_text(&workers[1], &widths);

        assert_eq!(
            display_column(&first, "Coder"),
            display_column(&second, "Longer")
        );
        assert_eq!(
            display_column(&first, "[idle]"),
            display_column(&second, "[stopped]")
        );
        assert_eq!(
            display_column(&first, "wd:checkout:main"),
            display_column(&second, "wd:checkout:main")
        );
    }

    #[test]
    fn worker_row_shows_external_attachment_effective_permissions() {
        let mut worker = worker("runtime-a", "worker-a", None);
        worker.workdir_attachments = vec![
            serde_json::from_value(serde_json::json!({
                "alias": "sessions",
                "effective_permissions": {"read": false, "write": false, "command": true},
                "working_directory": {
                    "working_directory_id": "external-1",
                    "display_name": "Session data",
                    "source": {
                        "kind": "external_grant",
                        "grant_id": "grant-1",
                        "grant_permissions": {"read": true, "write": false, "command": true}
                    },
                    "materializer_kind": "client_hosted_external",
                    "status": "active"
                }
            }))
            .unwrap(),
        ];

        assert_eq!(
            working_directory_text(&worker),
            "wd:sessions:Session data・COMMAND・external-1"
        );
    }

    #[test]
    fn picker_title_uses_backend_worker_wording() {
        let target = BackendRuntimeListTarget::new(
            "http://127.0.0.1:8787",
            Some("workspace-abcdef".to_string()),
            None,
        );
        assert_eq!(
            picker_title(&target),
            "backend workers   workspace: workspace-abcdef   runtime: all runtimes"
        );
    }
}
