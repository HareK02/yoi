use std::io;
use std::time::Duration;

use client::BackendWorkspaceProductClient;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Borders, List, ListItem, Paragraph, Wrap},
};
use ticket::{TicketListQuery, TicketSummary};

use crate::console::{enter_dashboard_fullscreen, leave_dashboard_fullscreen};

struct BackendDashboard {
    workspace_id: String,
    tickets: Vec<TicketSummary>,
    selected_ticket: usize,
    status: String,
}

pub async fn launch(
    base_url: String,
    workspace_id: String,
) -> Result<(), Box<dyn std::error::Error>> {
    let client = BackendWorkspaceProductClient::new(base_url, workspace_id.clone())?;
    let tickets = load(&client).await?;
    let mut app = BackendDashboard {
        workspace_id,
        tickets,
        selected_ticket: 0,
        status: "Backend Ticket authority selected".to_string(),
    };

    let mut terminal = enter_dashboard_fullscreen()?;
    let result = run_loop(&mut terminal, &mut app, client).await;
    let restore_result = leave_dashboard_fullscreen(&mut terminal);
    result?;
    restore_result?;
    Ok(())
}

async fn load(
    client: &BackendWorkspaceProductClient,
) -> Result<Vec<TicketSummary>, Box<dyn std::error::Error>> {
    let client = client.clone();
    tokio::task::spawn_blocking(move || {
        let tickets = client
            .list_tickets(&TicketListQuery::active())
            .map_err(|error| error.to_string())?;
        Ok::<_, String>(tickets)
    })
    .await
    .map_err(|error| format!("Backend dashboard loading task failed: {error}"))?
    .map_err(Into::into)
}

async fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut BackendDashboard,
    client: BackendWorkspaceProductClient,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut first_frame = true;
    let mut initial_snapshot_pending = false;
    loop {
        terminal.draw(|frame| draw(frame, app))?;
        if first_frame {
            first_frame = false;
            #[cfg(feature = "e2e-test")]
            {
                crate::e2e_observer::emit(
                    "backend_dashboard",
                    "panel_ready",
                    serde_json::json!({ "workspace_id": app.workspace_id }),
                );
                initial_snapshot_pending = true;
            }
        } else if initial_snapshot_pending {
            #[cfg(feature = "e2e-test")]
            emit_e2e_snapshot(app, "backend_dashboard_content_ready");
            initial_snapshot_pending = false;
        }
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                #[cfg(feature = "e2e-test")]
                crate::e2e_observer::emit(
                    "backend_dashboard",
                    "quit_requested",
                    serde_json::json!({}),
                );
                return Ok(());
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                #[cfg(feature = "e2e-test")]
                crate::e2e_observer::emit(
                    "backend_dashboard",
                    "quit_requested",
                    serde_json::json!({}),
                );
                return Ok(());
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.select_next();
                #[cfg(feature = "e2e-test")]
                emit_e2e_snapshot(app, "backend_dashboard_selection_changed");
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.select_previous();
                #[cfg(feature = "e2e-test")]
                emit_e2e_snapshot(app, "backend_dashboard_selection_changed");
            }
            KeyCode::Char('r') => match load(&client).await {
                Ok(tickets) => {
                    app.tickets = tickets;
                    app.clamp_selection();
                    app.status = "Reloaded from Backend authority".to_string();
                    #[cfg(feature = "e2e-test")]
                    emit_e2e_snapshot(app, "backend_dashboard_reloaded");
                }
                Err(error) => app.status = format!("Backend reload failed: {error}"),
            },
            KeyCode::Char('i') => {
                let Some(ticket_id) = app.selected_ticket_id() else {
                    app.status = "Select a Ticket before launching Intake".to_string();
                    continue;
                };
                let client = client.clone();
                match tokio::task::spawn_blocking(move || client.launch_ticket_intake(&ticket_id))
                    .await
                {
                    Ok(Ok(status)) => app.status = status,
                    Ok(Err(error)) => app.status = format!("Backend Intake launch failed: {error}"),
                    Err(error) => {
                        app.status = format!("Backend Intake launch task failed: {error}")
                    }
                }
            }
            KeyCode::Char('o') => {
                let client = client.clone();
                match tokio::task::spawn_blocking(move || client.start_workspace_orchestrator())
                    .await
                {
                    Ok(Ok(status)) => app.status = status,
                    Ok(Err(error)) => {
                        app.status = format!("Backend Orchestrator launch failed: {error}")
                    }
                    Err(error) => {
                        app.status = format!("Backend Orchestrator launch task failed: {error}")
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(feature = "e2e-test")]
fn emit_e2e_snapshot(app: &BackendDashboard, event: &'static str) {
    let tickets = app
        .tickets
        .iter()
        .map(|ticket| {
            serde_json::json!({
                "id": ticket.id,
                "resource_key": ticket.resource_key,
                "title": ticket.title,
                "workflow_state": ticket.workflow_state.as_str(),
            })
        })
        .collect::<Vec<_>>();
    crate::e2e_observer::emit(
        "backend_dashboard",
        event,
        serde_json::json!({
            "workspace_id": app.workspace_id,
            "focus": "tickets",
            "selected_ticket_id": app.selected_ticket_id(),
            "tickets": tickets,
            "status": app.status,
        }),
    );
}

impl BackendDashboard {
    fn select_next(&mut self) {
        self.selected_ticket = (self.selected_ticket + 1).min(self.tickets.len().saturating_sub(1));
    }

    fn select_previous(&mut self) {
        self.selected_ticket = self.selected_ticket.saturating_sub(1);
    }

    fn selected_ticket_id(&self) -> Option<String> {
        self.tickets
            .get(self.selected_ticket)
            .map(|ticket| ticket.id.clone())
    }

    fn clamp_selection(&mut self) {
        self.selected_ticket = self
            .selected_ticket
            .min(self.tickets.len().saturating_sub(1));
    }
}

fn draw(frame: &mut Frame<'_>, app: &BackendDashboard) {
    let areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            // Leave room for a wrapped cause and request reference on reload.
            Constraint::Length(
                if app.status.len() > frame.area().width.saturating_sub(2) as usize {
                    6
                } else {
                    4
                },
            ),
        ])
        .split(frame.area());
    frame.render_widget(
        Paragraph::new(format!(
            "Workspace {} · Backend product state",
            app.workspace_id
        ))
        .block(Block::default().borders(Borders::ALL).title("Panel")),
        areas[0],
    );

    draw_tickets(frame, areas[1], app);

    frame.render_widget(
        Paragraph::new(vec![
            Line::from("j/k move · r reload · i Intake · o Orchestrator · q quit"),
            Line::from(app.status.as_str()),
        ])
        .wrap(Wrap { trim: true })
        .block(Block::default().borders(Borders::ALL).title("Status")),
        areas[2],
    );
}

fn draw_tickets(frame: &mut Frame<'_>, area: Rect, app: &BackendDashboard) {
    let items = app.tickets.iter().enumerate().map(|(index, ticket)| {
        let marker = if index == app.selected_ticket {
            ">"
        } else {
            " "
        };
        ListItem::new(format!(
            "{marker} {} [{}] {}",
            ticket.resource_key.as_deref().unwrap_or(&ticket.id),
            ticket.workflow_state.as_str(),
            ticket.title
        ))
    });
    let style = focus_style(true);
    frame.render_widget(
        List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(style)
                .title(format!("Tickets ({})", app.tickets.len())),
        ),
        area,
    );
}

fn focus_style(focused: bool) -> Style {
    if focused {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reload_shows_the_wrapped_host_request_reference() {
        let reference = "01968f08-2122-7000-8000-000000000001";
        let app = BackendDashboard {
            workspace_id: "fixture".into(),
            tickets: vec![],
            selected_ticket: 0,
            status: format!(
                "Backend reload failed: HTTP 401: Host: replay (request_verified), request {reference}"
            ),
        };
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains(reference));
    }
    use super::*;

    #[test]
    fn backend_dashboard_navigation_is_bounded() {
        let mut app = BackendDashboard {
            workspace_id: "workspace-a".to_string(),
            tickets: Vec::new(),
            selected_ticket: 0,
            status: String::new(),
        };
        app.select_next();
        app.select_previous();
        assert_eq!(app.selected_ticket, 0);
    }
}
