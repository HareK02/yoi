use std::io::{self, IsTerminal, Write};
use std::time::Duration;

use client::{
    BackendCreateWorkerRequest, BackendCreateWorkerResponse, BackendRuntimeClientError,
    BackendRuntimeTarget, BackendWorkerLaunchOptions, BackendWorkerLaunchProfileCandidate,
    BackendWorkerLaunchRuntimeOption, BackendWorkerLaunchTarget, WorkerSessionAvailability,
    WorkspaceWorkerSessionResponse, WorkspaceWorkerSubject, create_backend_worker,
    get_backend_worker_launch_options, observe_backend_worker_session,
};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

use crate::backend_workspace_picker::select_backend_workspace;
use crate::console::{self, CreatedWorkerConsoleError};
use crate::inline_terminal::{InlineTerminal, with_inline_terminal};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Name,
    Runtime,
    Profile,
}

impl Field {
    fn next(self) -> Self {
        match self {
            Self::Name => Self::Runtime,
            Self::Runtime => Self::Profile,
            Self::Profile => Self::Name,
        }
    }

    fn previous(self) -> Self {
        match self {
            Self::Name => Self::Profile,
            Self::Runtime => Self::Name,
            Self::Profile => Self::Runtime,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Selection {
    runtime_id: String,
    display_name: String,
    profile: String,
}

struct FormState {
    field: Field,
    display_name: String,
    runtime_index: usize,
    profile_index: usize,
    status: String,
}

impl FormState {
    fn new(options: &BackendWorkerLaunchOptions) -> Self {
        let runtime_index = options
            .runtimes
            .iter()
            .position(runtime_supports_workdirless_creation)
            .unwrap_or(0);
        let profile_index = options
            .default_profile
            .as_deref()
            .and_then(|default| {
                options
                    .profiles
                    .iter()
                    .position(|candidate| candidate.id == default)
            })
            .unwrap_or(0);
        Self {
            field: Field::Name,
            display_name: "Worker".to_string(),
            runtime_index,
            profile_index,
            status: String::new(),
        }
    }

    fn current_runtime<'a>(
        &self,
        options: &'a BackendWorkerLaunchOptions,
    ) -> Option<&'a BackendWorkerLaunchRuntimeOption> {
        options.runtimes.get(self.runtime_index)
    }

    fn current_profile<'a>(
        &self,
        options: &'a BackendWorkerLaunchOptions,
    ) -> Option<&'a BackendWorkerLaunchProfileCandidate> {
        options.profiles.get(self.profile_index)
    }

    fn cycle_runtime(&mut self, options: &BackendWorkerLaunchOptions, delta: isize) {
        self.runtime_index = cycle_index(self.runtime_index, options.runtimes.len(), delta);
        self.status.clear();
    }

    fn cycle_profile(&mut self, options: &BackendWorkerLaunchOptions, delta: isize) {
        self.profile_index = cycle_index(self.profile_index, options.profiles.len(), delta);
        self.status.clear();
    }

    fn submit(&mut self, options: &BackendWorkerLaunchOptions) -> Option<Selection> {
        let display_name = self.display_name.trim();
        if display_name.is_empty() {
            self.status = "Worker name is required.".to_string();
            self.field = Field::Name;
            return None;
        }
        let Some(runtime) = self.current_runtime(options) else {
            self.status = "No Runtime is available in this Workspace.".to_string();
            self.field = Field::Runtime;
            return None;
        };
        if !runtime.worker_creation_available {
            self.status = "The selected Runtime cannot create Workers right now.".to_string();
            self.field = Field::Runtime;
            return None;
        }
        let Some(profile) = self.current_profile(options) else {
            self.status = "No Worker profile is available.".to_string();
            self.field = Field::Profile;
            return None;
        };
        Some(Selection {
            runtime_id: runtime.runtime_id.clone(),
            display_name: display_name.to_string(),
            profile: profile.id.clone(),
        })
    }
}

pub async fn run(mut target: BackendWorkerLaunchTarget) -> Result<(), Box<dyn std::error::Error>> {
    if target.workspace_id().is_none() {
        let Some(workspace) = select_backend_workspace(&target.base_url).await? else {
            return Ok(());
        };
        target.select_workspace(workspace);
    }

    let options = get_backend_worker_launch_options(&target).await?;
    let Some(selection) = select_worker(&options)? else {
        return Ok(());
    };
    launch(
        &target,
        selection,
        create_backend_worker,
        console::run_created_worker,
        observe_backend_worker_session,
        confirm_console_reconnect,
    )
    .await
}

type ConsoleResult = Result<(), Box<dyn std::error::Error>>;

// The only binding between an operation and a Worker is the response to this
// POST. The picker has no operation index; names and a replay of the POST are
// not read-only lookups. Never pass the request into console recovery.
async fn launch(
    target: &BackendWorkerLaunchTarget,
    selection: Selection,
    create: impl AsyncFnOnce(
        &BackendWorkerLaunchTarget,
        &BackendCreateWorkerRequest,
    ) -> Result<BackendCreateWorkerResponse, BackendRuntimeClientError>,
    mut connect: impl AsyncFnMut(BackendRuntimeTarget) -> Result<(), CreatedWorkerConsoleError>,
    observe: impl AsyncFn(
        &BackendRuntimeTarget,
    ) -> Result<WorkspaceWorkerSessionResponse, BackendRuntimeClientError>,
    mut confirm: impl FnMut(&str) -> std::io::Result<bool>,
) -> ConsoleResult {
    let request = request_from_selection(selection);
    let created = match create(target, &request).await {
        Ok(response) => response,
        Err(error) => {
            return Err(match error.worker_create_rejection_detail() {
                Some(detail) => format!("Worker creation rejected: {detail}. Console not started."),
                None => {
                    "Worker creation outcome unknown; console not started. Do not create again."
                        .to_owned()
                }
            }
            .into());
        }
    };
    if target.workspace_id() != Some(&created.workspace_id)
        || created.runtime_id != request.runtime_id
        || created.worker.runtime_id != created.runtime_id
        || created.worker.worker_id != created.worker_id
        || created.worker_id.trim().is_empty()
        || created
            .worker
            .workspace
            .workspace_id
            .as_ref()
            .is_some_and(|ws| ws != &created.workspace_id)
    {
        return Err("Worker creation result could not be verified; console not started. Do not create again.".into());
    }
    let runtime = target
        .runtime_target(created.runtime_id, created.worker_id)
        .map_err(|_| "Worker created; console target unavailable. Do not create again.")?;
    // Only failures before protocol opening offer a reconnect. Errors from the
    // running console aren't evidence that the connection failed to start.
    const CONNECTION_FAILED: &str =
        "Worker created; console connection failed. Do not create again.";
    const CONSOLE_FAILED: &str =
        "Worker created and connected; console failed. Do not create again.";
    match connect(runtime.clone()).await {
        Ok(()) => return Ok(()),
        Err(CreatedWorkerConsoleError::AfterOpening) => return Err(CONSOLE_FAILED.into()),
        Err(CreatedWorkerConsoleError::Connection) => {}
    }
    match confirm(CONNECTION_FAILED) {
        Ok(true) => {}
        Ok(false) => return Err(CONNECTION_FAILED.into()),
        Err(_) => return Err(format!("{CONNECTION_FAILED} Could not ask to reconnect.").into()),
    }
    // The original scoped target is immutable. The current GET must confirm a
    // matching live subject before the new WS request (which authorizes separately).
    match observe(&runtime).await {
        Ok(WorkspaceWorkerSessionResponse {
            subject:
                WorkspaceWorkerSubject::RuntimeWorker {
                    runtime_id,
                    worker_id,
                },
            observation: WorkerSessionAvailability::LiveProtocol,
        }) if runtime_id == runtime.runtime_id && worker_id == runtime.worker_id => {}
        _ => {
            return Err(format!(
                "{CONNECTION_FAILED} Cannot verify current access to the same live Worker; not reconnected."
            )
            .into());
        }
    }
    match connect(runtime).await {
        Ok(()) => Ok(()),
        Err(CreatedWorkerConsoleError::Connection) => {
            Err("Worker created; console reconnect failed. Do not create again.".into())
        }
        Err(CreatedWorkerConsoleError::AfterOpening) => Err(CONSOLE_FAILED.into()),
    }
}

fn confirm_console_reconnect(detail: &str) -> io::Result<bool> {
    let stderr = io::stderr();
    if !stderr.is_terminal() || !io::stdin().is_terminal() {
        // Without a visible prompt, do not consume input or infer consent.
        return Ok(false);
    }
    ask_console_reconnect(stderr, || event::poll(Duration::ZERO), event::read, detail)
}

fn ask_console_reconnect(
    mut output: impl Write,
    mut input_pending: impl FnMut() -> io::Result<bool>,
    mut read: impl FnMut() -> io::Result<Event>,
    detail: &str,
) -> io::Result<bool> {
    // Follow the ordinary stderr error format without a second viewport.
    // The enclosing TUI still owns raw mode.
    writeln!(output, "yoi: {detail} [r] Reconnect only  [Esc] Cancel\r")?;
    output.flush()?;
    // The write may block. Discard input queued before or during it, not just
    // keys already pending when the prompt started. Fail closed on a busy queue.
    let mut drained = 0;
    while input_pending()? {
        if drained == 256 {
            return Err(io::Error::other("Pending terminal input did not drain"));
        }
        // A queued Escape or Ctrl-C may cancel, but never authorize recovery.
        if reconnect_decision(read()?) == Some(false) {
            return Ok(false);
        }
        drained += 1;
    }
    loop {
        if let Some(reconnect) = reconnect_decision(read()?) {
            return Ok(reconnect);
        }
    }
}

fn reconnect_decision(event: Event) -> Option<bool> {
    if let Event::Key(key) = event
        && key.kind == KeyEventKind::Press
    {
        match (key.code, key.modifiers) {
            (KeyCode::Char('r'), KeyModifiers::NONE) => return Some(true),
            (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => return Some(false),
            _ => {}
        }
    }
    None
}

fn request_from_selection(selection: Selection) -> BackendCreateWorkerRequest {
    BackendCreateWorkerRequest {
        runtime_id: selection.runtime_id,
        display_name: selection.display_name,
        singleton_key: None,
        profile: Some(selection.profile),
        initial_submit: Vec::new(),
        workdir_attachments: Vec::new(),
        feature_connections: Default::default(),
        control_operation_id: Some(uuid::Uuid::now_v7().to_string()),
        authorization: client::BackendWorkerCreationAuthorization::Assignment { assignment: None },
    }
}

const VIEWPORT_LINES: u16 = 14;

fn select_worker(
    options: &BackendWorkerLaunchOptions,
) -> Result<Option<Selection>, Box<dyn std::error::Error>> {
    with_inline_terminal(VIEWPORT_LINES, |terminal| run_form(terminal, options))
}

fn run_form(
    terminal: &mut InlineTerminal,
    options: &BackendWorkerLaunchOptions,
) -> Result<Option<Selection>, Box<dyn std::error::Error>> {
    let mut state = FormState::new(options);

    loop {
        terminal.draw(|frame| render(frame, &state, options))?;
        let event = event::read()?;
        let Event::Key(key) = event else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Ok(None);
        }

        match key.code {
            KeyCode::Esc => {
                return Ok(None);
            }
            KeyCode::Tab | KeyCode::Down => {
                state.field = state.field.next();
                state.status.clear();
            }
            KeyCode::BackTab | KeyCode::Up => {
                state.field = state.field.previous();
                state.status.clear();
            }
            KeyCode::Left => match state.field {
                Field::Runtime => state.cycle_runtime(options, -1),
                Field::Profile => state.cycle_profile(options, -1),
                Field::Name => {}
            },
            KeyCode::Right => match state.field {
                Field::Runtime => state.cycle_runtime(options, 1),
                Field::Profile => state.cycle_profile(options, 1),
                Field::Name => {}
            },
            KeyCode::Enter => {
                if let Some(selection) = state.submit(options) {
                    return Ok(Some(selection));
                }
            }
            KeyCode::Backspace if state.field == Field::Name => {
                state.display_name.pop();
                state.status.clear();
            }
            KeyCode::Char(character)
                if state.field == Field::Name
                    && !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !character.is_control() =>
            {
                state.display_name.push(character);
                state.status.clear();
            }
            _ => {}
        }
    }
}

fn render(frame: &mut ratatui::Frame<'_>, state: &FormState, options: &BackendWorkerLaunchOptions) {
    let area = frame.area();
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Min(1),
        ])
        .split(area);

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                "New Backend Worker",
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!("  Workspace: {}", options.workspace_id)),
        ])),
        vertical[0],
    );

    let focused = Style::default().fg(Color::Cyan);
    frame.render_widget(
        Paragraph::new(state.display_name.as_str()).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Name ")
                .border_style(if state.field == Field::Name {
                    focused
                } else {
                    Style::default()
                }),
        ),
        vertical[1],
    );

    let runtime_text = state
        .current_runtime(options)
        .map(runtime_label)
        .unwrap_or_else(|| "No Runtime available".to_string());
    frame.render_widget(
        Paragraph::new(runtime_text).block(
            Block::default()
                .borders(Borders::ALL)
                .title(runtime_title(state, options))
                .border_style(if state.field == Field::Runtime {
                    focused
                } else {
                    Style::default()
                }),
        ),
        vertical[2],
    );

    let profile_text = state
        .current_profile(options)
        .map(|profile| {
            if profile.description.is_empty() {
                profile.label.clone()
            } else {
                format!("{} — {}", profile.label, profile.description)
            }
        })
        .unwrap_or_else(|| "No profile available".to_string());
    frame.render_widget(
        Paragraph::new(profile_text).block(
            Block::default()
                .borders(Borders::ALL)
                .title(profile_title(state, options))
                .border_style(if state.field == Field::Profile {
                    focused
                } else {
                    Style::default()
                }),
        ),
        vertical[3],
    );

    let status = if state.status.is_empty() {
        "Tab/↑/↓: field  ←/→: choice  Enter: create  Esc/Ctrl-C: cancel"
    } else {
        state.status.as_str()
    };
    frame.render_widget(
        Paragraph::new(status)
            .style(if state.status.is_empty() {
                Style::default().fg(Color::DarkGray)
            } else {
                Style::default().fg(Color::Yellow)
            })
            .wrap(Wrap { trim: true }),
        vertical[4],
    );

    if state.field == Field::Name {
        let max_cursor = vertical[1].width.saturating_sub(2) as usize;
        frame.set_cursor_position((
            vertical[1].x + 1 + state.display_name.chars().count().min(max_cursor) as u16,
            vertical[1].y + 1,
        ));
    }
}

fn runtime_title(state: &FormState, options: &BackendWorkerLaunchOptions) -> String {
    if options.runtimes.is_empty() {
        " Runtime ".to_string()
    } else {
        format!(
            " Runtime ({}/{}) ",
            state.runtime_index + 1,
            options.runtimes.len()
        )
    }
}

fn profile_title(state: &FormState, options: &BackendWorkerLaunchOptions) -> String {
    if options.profiles.is_empty() {
        " Profile ".to_string()
    } else {
        format!(
            " Profile ({}/{}) ",
            state.profile_index + 1,
            options.profiles.len()
        )
    }
}

fn runtime_label(runtime: &BackendWorkerLaunchRuntimeOption) -> String {
    let availability = if !runtime.worker_creation_available {
        "unavailable"
    } else if runtime.supports_workdir_attachments {
        "optional workdirs"
    } else {
        "no workdir"
    };
    format!(
        "{} [{}] — {availability}",
        runtime.display_name, runtime.runtime_id
    )
}

fn runtime_supports_workdirless_creation(runtime: &BackendWorkerLaunchRuntimeOption) -> bool {
    runtime.worker_creation_available
}

fn cycle_index(current: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    (current as isize + delta).rem_euclid(len as isize) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use client::{BackendDiagnostic, BackendWorkerLaunchOptions};

    fn options() -> BackendWorkerLaunchOptions {
        BackendWorkerLaunchOptions {
            workspace_id: "workspace-1".to_string(),
            runtimes: vec![
                BackendWorkerLaunchRuntimeOption {
                    runtime_id: "external".to_string(),
                    display_name: "External".to_string(),
                    built_in: false,
                    worker_creation_available: true,
                    supports_workdir_attachments: true,
                    status: "online".to_string(),
                    diagnostics: Vec::new(),
                },
                BackendWorkerLaunchRuntimeOption {
                    runtime_id: "embedded".to_string(),
                    display_name: "Embedded".to_string(),
                    built_in: true,
                    worker_creation_available: true,
                    supports_workdir_attachments: false,
                    status: "online".to_string(),
                    diagnostics: Vec::new(),
                },
            ],
            profiles: vec![
                BackendWorkerLaunchProfileCandidate {
                    id: "builtin:default".to_string(),
                    label: "Default".to_string(),
                    description: String::new(),
                    feature_connections: Default::default(),
                },
                BackendWorkerLaunchProfileCandidate {
                    id: "builtin:coder".to_string(),
                    label: "Coder".to_string(),
                    description: "Ticket implementation".to_string(),
                    feature_connections: Default::default(),
                },
            ],
            default_profile: Some("builtin:coder".to_string()),
            repositories: Vec::new(),
            working_directories: Vec::new(),
            diagnostics: Vec::<BackendDiagnostic>::new(),
        }
    }

    #[test]
    fn defaults_to_workdirless_runtime_and_backend_default_profile() {
        let options = options();
        let state = FormState::new(&options);
        assert_eq!(
            state.current_runtime(&options).unwrap().runtime_id,
            "external"
        );
        assert_eq!(state.current_profile(&options).unwrap().id, "builtin:coder");
        assert_eq!(state.display_name, "Worker");
    }

    #[test]
    fn attachment_capable_runtime_can_submit_without_resources() {
        let options = options();
        let mut state = FormState::new(&options);
        state.runtime_index = 0;
        assert_eq!(state.submit(&options).unwrap().runtime_id, "external");
    }

    #[test]
    fn selection_builds_workdirless_create_request() {
        let request = request_from_selection(Selection {
            runtime_id: "embedded".to_string(),
            display_name: "Coder one".to_string(),
            profile: "builtin:coder".to_string(),
        });
        assert_eq!(request.runtime_id, "embedded");
        assert_eq!(request.display_name, "Coder one");
        assert_eq!(request.profile.as_deref(), Some("builtin:coder"));
        assert!(request.initial_submit.is_empty());
        assert!(request.workdir_attachments.is_empty());
    }

    fn selection() -> Selection {
        Selection {
            runtime_id: "private-runtime".into(),
            display_name: "private-name".into(),
            profile: "builtin:default".into(),
        }
    }

    fn target() -> BackendWorkerLaunchTarget {
        BackendWorkerLaunchTarget::new("https://example.invalid", Some("private-workspace".into()))
    }

    fn receipt() -> BackendCreateWorkerResponse {
        serde_json::from_value(serde_json::json!({
            "workspace_id":"private-workspace", "runtime_id":"private-runtime", "worker_id":"private-worker", "console_href":"private-href", "diagnostics":[],
            "worker":{
                "runtime_id":"private-runtime", "worker_id":"private-worker", "host_id":"host", "display_name":"private-name", "label":"worker",
                "tags":[], "diagnostics":[], "workspace":{"visibility":"workspace", "identity":"workspace", "workspace_id":"private-workspace"},
                "state":"idle", "pinned":false, "retention_state":"resident", "implementation":{"kind":"embedded", "display_hint":"Embedded"}
            }
        })).unwrap()
    }

    #[tokio::test]
    async fn rejected_unknown_and_mismatched_creation_have_distinct_safe_errors() {
        use protocol::control_failure::RuntimeControlCause;
        use server_api::{RepositoryApiError, client_support::ClientError};

        let mut mismatched = receipt();
        mismatched.worker.worker_id = "private-other".into();
        let rejection = |typed| {
            let error =
                RepositoryApiError::new(400, "spawn_workdir_missing", "private-cause", vec![]);
            let error = if typed {
                error.with_control(RuntimeControlCause::SpawnWorkdirMissing)
            } else {
                error
            };
            Err(BackendRuntimeClientError::WorkerCreateApi(
                ClientError::Public {
                    status: "400".parse().unwrap(),
                    error: error.into(),
                },
            ))
        };
        for (result, expected) in [
            (
                rejection(true),
                "Worker creation rejected: a requested Workdir is not registered in this Workspace. Console not started.",
            ),
            (
                rejection(false),
                "Worker creation outcome unknown; console not started. Do not create again.",
            ),
            (
                Err(BackendRuntimeClientError::Protocol("private-lost".into())),
                "Worker creation outcome unknown; console not started. Do not create again.",
            ),
            (
                Ok(mismatched),
                "Worker creation result could not be verified; console not started. Do not create again.",
            ),
        ] {
            let mut posts = Vec::new();
            let message = launch(
                &target(),
                selection(),
                async |_, request| {
                    posts.push(request.control_operation_id.clone().unwrap());
                    result
                },
                async |_| panic!("no console"),
                async |_| panic!("no guessed lookup"),
                |_| panic!("no recovery"),
            )
            .await
            .unwrap_err()
            .to_string();
            assert_eq!(posts.len(), 1);
            assert_eq!(message, expected);
            assert!(!message.contains(&posts[0]));
            assert!(!message.contains("private-"));
        }
    }

    #[test]
    fn input_queued_before_or_during_prompt_output_cannot_authorize_reconnect() {
        use crossterm::event::KeyEvent;
        use std::cell::Cell;

        struct PromptOutput<'a> {
            bytes: &'a mut Vec<u8>,
            pending: &'a Cell<usize>,
        }

        impl Write for PromptOutput<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.bytes.write(bytes)
            }

            fn flush(&mut self) -> io::Result<()> {
                // Another key arrives while the prompt is still being written.
                self.pending.set(self.pending.get() + 1);
                Ok(())
            }
        }

        for (decision, accepted) in [(KeyCode::Esc, false), (KeyCode::Char('r'), true)] {
            let mut bytes = Vec::new();
            let pending = Cell::new(1); // One key was queued before the prompt.
            let output = PromptOutput {
                bytes: &mut bytes,
                pending: &pending,
            };
            let mut keys = [
                KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
                KeyEvent::new_with_kind(
                    KeyCode::Char('r'),
                    KeyModifiers::NONE,
                    KeyEventKind::Repeat,
                ),
                KeyEvent::new(decision, KeyModifiers::NONE),
            ]
            .into_iter();
            let result = ask_console_reconnect(
                output,
                || Ok(pending.get() > 0),
                || {
                    let key = if let Some(count) = pending.get().checked_sub(1) {
                        pending.set(count);
                        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE)
                    } else {
                        keys.next().expect("prompt consumed a decision")
                    };
                    Ok(Event::Key(key))
                },
                "Worker created; console connection failed. Do not create again.",
            )
            .unwrap();
            assert_eq!(result, accepted);
            assert_eq!(pending.get(), 0);
            assert!(keys.next().is_none());
            assert_eq!(bytes, b"yoi: Worker created; console connection failed. Do not create again. [r] Reconnect only  [Esc] Cancel\r\n");
        }
    }

    #[tokio::test]
    async fn console_recovery_requires_consent_and_current_matching_live_subject() {
        for case in [
            "success",
            "cancel",
            "after_opening",
            "reconnect",
            "reconnect_failed",
            "early_eof",
            "revoked",
            "wrong_worker",
            "wrong_runtime",
            "unavailable",
        ] {
            let mut posts = vec![];
            let mut connections = vec![];
            let mut prompts = vec![];
            let observations = std::cell::RefCell::new(Vec::new());
            let result = launch(
                &target(),
                selection(),
                async |_, request| {
                    posts.push(request.control_operation_id.clone().unwrap());
                    Ok(receipt())
                },
                async |runtime| {
                    connections.push(runtime);
                    let (socket, peer) = client::transport::in_process::Socket::pair();
                    let mut client = client::Client::new(socket);
                    let error = protocol::Event::Error {
                        code: protocol::ErrorCode::Internal,
                        message: "private-console".into(),
                    };
                    let ready = matches!(case, "success" | "after_opening")
                        || (case != "reconnect_failed" && connections.len() == 2);
                    if ready {
                        let greeting = protocol::Event::Greeting {
                            greeting: protocol::Greeting {
                                worker_name: "test".into(),
                                cwd: "".into(),
                                provider: "test".into(),
                                model: "test".into(),
                                reasoning: None,
                                scope_summary: "".into(),
                                tools: vec![],
                                context_window: 0,
                                context_tokens: 0,
                                context_usage: None,
                            },
                        };
                        peer.send(protocol::stream::encode_event(&greeting).unwrap())
                            .await
                            .unwrap();
                    }
                    if case != "early_eof" || ready {
                        peer.send(protocol::stream::encode_event(&error).unwrap())
                            .await
                            .unwrap();
                    }
                    drop(peer);
                    // The same Error after the opening belongs to the ordinary console.
                    let first = console::created_worker_opening(&mut client)
                        .await
                        .map_err(|_| CreatedWorkerConsoleError::Connection)?;
                    assert!(matches!(first, protocol::Event::Greeting { .. }));
                    assert!(matches!(
                        client.next_event().await.unwrap(),
                        Some(protocol::Event::Error { .. })
                    ));
                    if case == "after_opening" {
                        Err(CreatedWorkerConsoleError::AfterOpening)
                    } else {
                        Ok(())
                    }
                },
                async |runtime| {
                    observations.borrow_mut().push(runtime.clone());
                    assert!(!matches!(case, "success" | "cancel" | "after_opening"));
                    assert_eq!(runtime.worker_id, "private-worker");
                    let observation = match case {
                        "revoked" => {
                            return Err(BackendRuntimeClientError::Protocol(
                                "private-denied".into(),
                            ));
                        }
                        "unavailable" => WorkerSessionAvailability::Unavailable {
                            reason: client::WorkerSessionUnavailableReason::StorageUnavailable,
                            message: "private-error".into(),
                        },
                        _ => WorkerSessionAvailability::LiveProtocol,
                    };
                    Ok(WorkspaceWorkerSessionResponse {
                        subject: WorkspaceWorkerSubject::RuntimeWorker {
                            runtime_id: if case == "wrong_runtime" {
                                "private-other-runtime".into()
                            } else {
                                runtime.runtime_id.clone()
                            },
                            worker_id: if case == "wrong_worker" {
                                "private-other".into()
                            } else {
                                runtime.worker_id.clone()
                            },
                        },
                        observation,
                    })
                },
                |message| {
                    prompts.push(message.to_owned());
                    Ok(case != "cancel")
                },
            )
            .await;
            assert_eq!(posts.len(), 1);
            assert_eq!(
                connections.len(),
                if matches!(case, "reconnect" | "early_eof" | "reconnect_failed") {
                    2
                } else {
                    1
                }
            );
            assert_eq!(connections.first(), connections.last());
            assert!(connections[0].initial_notice.is_none());
            assert_eq!(
                prompts.len(),
                usize::from(!matches!(case, "success" | "after_opening"))
            );
            let observations = observations.into_inner();
            assert_eq!(
                observations.len(),
                usize::from(!matches!(case, "success" | "cancel" | "after_opening"))
            );
            if let Some(observed) = observations.first() {
                assert_eq!(observed, &connections[0]);
            }
            if matches!(case, "success" | "reconnect" | "early_eof") {
                result.unwrap();
            } else {
                let detail = result.unwrap_err().to_string();
                let expected = match case {
                    "after_opening" => {
                        "Worker created and connected; console failed. Do not create again."
                    }
                    "reconnect_failed" => {
                        "Worker created; console reconnect failed. Do not create again."
                    }
                    "cancel" => "Worker created; console connection failed. Do not create again.",
                    _ => {
                        "Worker created; console connection failed. Do not create again. Cannot verify current access to the same live Worker; not reconnected."
                    }
                };
                assert_eq!(detail, expected);
                assert!(!detail.contains(&posts[0]));
                assert!(!detail.contains("private-"));
            }
            for message in prompts {
                assert_eq!(
                    message,
                    "Worker created; console connection failed. Do not create again."
                );
                assert!(!message.contains(&posts[0]));
                assert!(!message.contains("private-"));
            }
        }
    }
}
