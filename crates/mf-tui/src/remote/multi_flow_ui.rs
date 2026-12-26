//! Interactive multi-flow dashboard for attaching to `mf serve` (`ServerMode::MultiFlow`).

use crate::{
    clipboard::{Clipboard, SystemClipboard},
    remote::{
        ConnectionState, HttpClient, RemoteConfig, RemoteError, RemoteEvent, WsClientHandle,
        schedules_ui,
    },
    run::{SignalGuard, TerminalGuard, terminal_area},
    selection::{SelectionMouseOutcome, ViewportSelection},
};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use mf_protocol::{
    GlobalEvent, ServerInfo, WsServerMessage,
    flows::{FlowInfo, FlowKind},
    schedules::{ScheduleInfo, ScheduleState, UpdateScheduleRequest},
    workflow::{RestartPolicy, RunEvent, RunState, RunSummary},
};
use ratatui::{
    Frame, Terminal, TerminalOptions, Viewport,
    backend::CrosstermBackend,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap},
};
use snafu::{ResultExt, Snafu, ensure};
use std::{
    cell::RefCell,
    io::{self, IsTerminal, Write},
    sync::atomic::Ordering,
    time::Duration,
};

#[derive(Debug, Snafu)]
pub enum RemoteMultiFlowError {
    #[snafu(transparent)]
    Remote { source: RemoteError },
    #[snafu(display("TUI requires terminal stdin and stderr"))]
    TerminalRequired,
    #[snafu(display("could not interact with terminal: {source}"))]
    Terminal { source: io::Error },
}

#[derive(Clone, Debug)]
pub enum MultiFlowAction {
    Detach,
    OpenWorkflow {
        flow: Box<FlowInfo>,
        run_id: Option<String>,
    },
    OpenChat {
        flow: Box<FlowInfo>,
        session_id: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pane {
    Flows,
    Runs,
    Schedules,
}

impl Pane {
    fn next(self) -> Self {
        match self {
            Self::Flows => Self::Runs,
            Self::Runs => Self::Schedules,
            Self::Schedules => Self::Flows,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::Flows => Self::Schedules,
            Self::Runs => Self::Flows,
            Self::Schedules => Self::Runs,
        }
    }
}

struct MultiFlowDashboard {
    endpoint_label: String,
    connection: ConnectionState,
    ever_connected: bool,
    needs_refresh: bool,
    flows: Vec<FlowInfo>,
    runs: Vec<RunSummary>,
    schedules: Vec<ScheduleInfo>,
    focus: Pane,
    selected_flow: usize,
    selected_run: usize,
    selected_schedule: usize,
    confirm_delete_schedule: Option<String>,
    notice: Option<String>,
    action: Option<MultiFlowAction>,
    selection: RefCell<ViewportSelection>,
    clipboard: Box<dyn Clipboard>,
}

impl MultiFlowDashboard {
    fn new(endpoint_label: String, server: &ServerInfo) -> Self {
        let mut flows = server.flows.clone().unwrap_or_default();
        flows.sort_by(|a, b| a.name.cmp(&b.name));
        Self {
            endpoint_label,
            connection: ConnectionState::Connecting,
            ever_connected: false,
            needs_refresh: false,
            flows,
            runs: Vec::new(),
            schedules: Vec::new(),
            focus: Pane::Flows,
            selected_flow: 0,
            selected_run: 0,
            selected_schedule: 0,
            confirm_delete_schedule: None,
            notice: None,
            action: None,
            selection: RefCell::default(),
            clipboard: Box::new(SystemClipboard),
        }
    }

    fn selected_flow(&self) -> Option<&FlowInfo> {
        self.flows.get(self.selected_flow)
    }

    fn selected_run(&self) -> Option<&RunSummary> {
        self.runs.get(self.selected_run)
    }

    fn selected_schedule(&self) -> Option<&ScheduleInfo> {
        self.schedules.get(self.selected_schedule)
    }

    fn clamp_selections(&mut self) {
        if self.flows.is_empty() {
            self.selected_flow = 0;
        } else {
            self.selected_flow = self.selected_flow.min(self.flows.len() - 1);
        }
        if self.runs.is_empty() {
            self.selected_run = 0;
        } else {
            self.selected_run = self.selected_run.min(self.runs.len() - 1);
        }
        if self.schedules.is_empty() {
            self.selected_schedule = 0;
        } else {
            self.selected_schedule = self.selected_schedule.min(self.schedules.len() - 1);
        }
    }

    fn upsert_flow(&mut self, flow: FlowInfo) {
        let selected_name = self.selected_flow().map(|f| f.name.clone());
        if let Some(existing) = self.flows.iter_mut().find(|f| f.name == flow.name) {
            *existing = flow;
        } else {
            self.flows.push(flow);
            self.flows.sort_by(|a, b| a.name.cmp(&b.name));
        }
        if let Some(name) = selected_name
            && let Some(pos) = self.flows.iter().position(|f| f.name == name)
        {
            self.selected_flow = pos;
        }
        self.clamp_selections();
    }

    fn remove_flow(&mut self, name: &str) {
        self.flows.retain(|f| f.name != name);
        self.clamp_selections();
    }

    fn upsert_run(&mut self, run: RunSummary) {
        if let Some(existing) = self.runs.iter_mut().find(|r| r.run_id == run.run_id) {
            *existing = run;
        } else {
            self.runs.insert(0, run);
        }
        self.clamp_selections();
    }

    fn set_flows(&mut self, mut flows: Vec<FlowInfo>) {
        let selected_name = self.selected_flow().map(|f| f.name.clone());
        flows.sort_by(|a, b| a.name.cmp(&b.name));
        self.flows = flows;
        if let Some(name) = selected_name
            && let Some(pos) = self.flows.iter().position(|f| f.name == name)
        {
            self.selected_flow = pos;
        }
        self.clamp_selections();
    }

    fn set_runs(&mut self, runs: Vec<RunSummary>) {
        let selected_id = self.selected_run().map(|r| r.run_id.clone());
        self.runs = runs;
        if let Some(id) = selected_id
            && let Some(pos) = self.runs.iter().position(|r| r.run_id == id)
        {
            self.selected_run = pos;
        }
        self.clamp_selections();
    }

    fn set_schedules(&mut self, mut schedules: Vec<ScheduleInfo>) {
        let selected_id = self.selected_schedule().map(|s| s.id.clone());
        schedules_ui::sort_schedules(&mut schedules);
        self.schedules = schedules;
        if let Some(id) = selected_id
            && let Some(pos) = self.schedules.iter().position(|s| s.id == id)
        {
            self.selected_schedule = pos;
        }
        self.clamp_selections();
    }

    fn upsert_schedule(&mut self, schedule: ScheduleInfo) {
        let selected_id = self.selected_schedule().map(|s| s.id.clone());
        schedules_ui::upsert_schedule(&mut self.schedules, schedule);
        if let Some(id) = selected_id
            && let Some(pos) = self.schedules.iter().position(|s| s.id == id)
        {
            self.selected_schedule = pos;
        }
        self.clamp_selections();
    }

    fn remove_schedule(&mut self, id: &str) {
        if self.confirm_delete_schedule.as_deref() == Some(id) {
            self.confirm_delete_schedule = None;
        }
        schedules_ui::remove_schedule(&mut self.schedules, id);
        self.clamp_selections();
    }

    fn active_run_count(&self) -> usize {
        self.runs.iter().filter(|r| !r.state.is_terminal()).count()
    }

    fn flow_run_counts(&self, flow_name: &str) -> (usize, usize) {
        let mut active = 0usize;
        let mut total = 0usize;
        for run in &self.runs {
            if run.flow.as_deref() == Some(flow_name) {
                total += 1;
                if !run.state.is_terminal() {
                    active += 1;
                }
            }
        }
        (active, total)
    }

    fn flow_schedule_counts(&self, flow_name: &str) -> (usize, usize) {
        let mut active = 0usize;
        let mut total = 0usize;
        for schedule in &self.schedules {
            if schedule.flow == flow_name {
                total += 1;
                if schedule.state == ScheduleState::Active {
                    active += 1;
                }
            }
        }
        (active, total)
    }

    fn handle_remote_event(&mut self, event: RemoteEvent) {
        match event {
            RemoteEvent::Connection(state) => {
                if matches!(state, ConnectionState::Connected) {
                    if self.ever_connected {
                        self.needs_refresh = true;
                    }
                    self.ever_connected = true;
                }
                self.connection = state;
            }
            RemoteEvent::ObservationFrame(_) => {}
            RemoteEvent::Message(msg) => match *msg {
                WsServerMessage::RunsSnapshot { runs } => {
                    self.set_runs(runs);
                }
                WsServerMessage::RunEvent { event } => match event {
                    RunEvent::Created { run }
                    | RunEvent::Updated { run }
                    | RunEvent::Finished { run } => {
                        self.upsert_run(run);
                    }
                    RunEvent::Output { .. } => {}
                },
                WsServerMessage::GlobalEvent { event } => match event {
                    GlobalEvent::FlowRegistered { flow } => {
                        let name = flow.name.clone();
                        self.upsert_flow(*flow);
                        self.notice = Some(format!("Flow `{name}` registered"));
                    }
                    GlobalEvent::FlowReloaded { flow, warning } => {
                        let name = flow.name.clone();
                        self.upsert_flow(*flow);
                        self.notice =
                            Some(warning.unwrap_or_else(|| format!("Reloaded flow `{name}`")));
                    }
                    GlobalEvent::FlowUnregistered { name } => {
                        self.remove_flow(&name);
                        self.notice = Some(format!("Flow `{name}` unregistered"));
                    }
                    GlobalEvent::ModelSelected {
                        flow: Some(flow_name),
                        model,
                        context_window,
                        ..
                    } => {
                        if let Some(entry) = self.flows.iter_mut().find(|f| f.name == flow_name)
                            && let Some(chat) = entry.chat.as_mut()
                        {
                            chat.active_model = model;
                            chat.active_context_window = context_window;
                            chat.loading_default_model = false;
                        }
                    }
                    GlobalEvent::ContextWindowUpdated {
                        flow: Some(flow_name),
                        model,
                        context_window,
                    } => {
                        if let Some(entry) = self.flows.iter_mut().find(|f| f.name == flow_name)
                            && let Some(chat) = entry.chat.as_mut()
                            && chat.active_model.as_deref() == Some(model.as_str())
                        {
                            chat.active_context_window = context_window;
                        }
                    }
                    GlobalEvent::WorkflowReloaded {
                        flow: Some(flow_name),
                        server,
                        warning,
                    } => {
                        if let Some(entry) = self.flows.iter_mut().find(|f| f.name == flow_name) {
                            entry.workflow_id = server.workflow_id;
                            entry.description = server.description;
                            if server.workflow.is_some() {
                                entry.workflow = server.workflow;
                            }
                            if server.chat.is_some() {
                                entry.chat = server.chat;
                            }
                            self.notice = Some(
                                warning.unwrap_or_else(|| format!("Reloaded flow `{flow_name}`")),
                            );
                        }
                    }
                    GlobalEvent::ScheduleCreated { schedule } => {
                        let label = schedules_ui::schedule_display_name(&schedule);
                        self.upsert_schedule(*schedule);
                        self.notice = Some(format!("Schedule `{label}` created"));
                    }
                    GlobalEvent::ScheduleUpdated { schedule } => {
                        self.upsert_schedule(*schedule);
                    }
                    GlobalEvent::ScheduleDeleted { id, .. } => {
                        self.remove_schedule(&id);
                        self.notice = Some(format!(
                            "Schedule `{}` deleted",
                            schedules_ui::short_schedule_id(&id)
                        ));
                    }
                    GlobalEvent::SessionDeleted { .. }
                    | GlobalEvent::ModelSelected { flow: None, .. }
                    | GlobalEvent::ContextWindowUpdated { flow: None, .. }
                    | GlobalEvent::WorkflowReloaded { flow: None, .. } => {}
                },
                WsServerMessage::Error(error) => {
                    self.notice = Some(error.message);
                }
                _ => {}
            },
        }
    }

    fn refresh(&mut self, runtime: &tokio::runtime::Runtime, http: &HttpClient) {
        match runtime.block_on(http.list_flows()) {
            Ok(reply) => {
                self.set_flows(reply.flows);
                if let Ok(runs) = runtime.block_on(http.list_runs()) {
                    self.set_runs(runs.runs);
                }
                if let Ok(schedules) = runtime.block_on(http.list_schedules(None)) {
                    self.set_schedules(schedules.schedules);
                }
                self.notice = Some("Refreshed flows, runs, and schedules".into());
            }
            Err(error) => {
                self.notice = Some(format!("Refresh failed: {error}"));
            }
        }
    }

    fn handle_key(
        &mut self,
        key: KeyEvent,
        runtime: &tokio::runtime::Runtime,
        http: &HttpClient,
    ) -> bool {
        let ctrl_c =
            key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl_c || key.code == KeyCode::Char('q') {
            self.action = Some(MultiFlowAction::Detach);
            return true;
        }
        if key.code != KeyCode::Char('d') {
            self.confirm_delete_schedule = None;
        }
        match key.code {
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                self.focus = self.focus.next();
            }
            KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
                self.focus = self.focus.prev();
            }
            KeyCode::Up | KeyCode::Char('k') => match self.focus {
                Pane::Flows => self.selected_flow = self.selected_flow.saturating_sub(1),
                Pane::Runs => self.selected_run = self.selected_run.saturating_sub(1),
                Pane::Schedules => {
                    self.selected_schedule = self.selected_schedule.saturating_sub(1);
                }
            },
            KeyCode::Down | KeyCode::Char('j') => match self.focus {
                Pane::Flows => {
                    if !self.flows.is_empty() {
                        self.selected_flow = (self.selected_flow + 1).min(self.flows.len() - 1);
                    }
                }
                Pane::Runs => {
                    if !self.runs.is_empty() {
                        self.selected_run = (self.selected_run + 1).min(self.runs.len() - 1);
                    }
                }
                Pane::Schedules => {
                    if !self.schedules.is_empty() {
                        self.selected_schedule =
                            (self.selected_schedule + 1).min(self.schedules.len() - 1);
                    }
                }
            },
            KeyCode::Enter => match self.focus {
                Pane::Flows => {
                    if let Some(flow) = self.selected_flow().cloned() {
                        self.action = Some(match flow.kind {
                            FlowKind::Workflow => MultiFlowAction::OpenWorkflow {
                                flow: Box::new(flow),
                                run_id: None,
                            },
                            FlowKind::Chat => MultiFlowAction::OpenChat {
                                flow: Box::new(flow),
                                session_id: None,
                            },
                        });
                        return true;
                    }
                }
                Pane::Runs => {
                    if let Some(run) = self.selected_run().cloned() {
                        if let Some(flow_name) = run.flow.as_deref()
                            && let Some(flow) = self
                                .flows
                                .iter()
                                .find(|f| f.name == flow_name && f.kind == FlowKind::Workflow)
                                .cloned()
                        {
                            self.action = Some(MultiFlowAction::OpenWorkflow {
                                flow: Box::new(flow),
                                run_id: Some(run.run_id),
                            });
                            return true;
                        }
                        let label = run.flow.as_deref().unwrap_or("<unknown>");
                        self.notice = Some(format!(
                            "Cannot open run `{}`: workflow flow `{label}` is not registered",
                            short_id(&run.run_id)
                        ));
                    }
                }
                Pane::Schedules => {
                    if let Some(schedule) = self.selected_schedule().cloned() {
                        if let Some(flow) =
                            self.flows.iter().find(|f| f.name == schedule.flow).cloned()
                        {
                            self.action = Some(match flow.kind {
                                FlowKind::Workflow => MultiFlowAction::OpenWorkflow {
                                    flow: Box::new(flow),
                                    run_id: schedule.last_run_id,
                                },
                                FlowKind::Chat => MultiFlowAction::OpenChat {
                                    flow: Box::new(flow),
                                    session_id: schedule.last_session_id,
                                },
                            });
                            return true;
                        }
                        self.notice = Some(format!(
                            "Cannot open schedule `{}`: flow `{}` is not registered",
                            schedules_ui::schedule_display_name(&schedule),
                            schedule.flow
                        ));
                    }
                }
            },
            KeyCode::Char('p') => {
                if self.focus == Pane::Schedules
                    && let Some(schedule) = self.selected_schedule().cloned()
                {
                    let next_enabled = !schedule.enabled;
                    let label = schedules_ui::schedule_display_name(&schedule);
                    match runtime.block_on(http.update_schedule(
                        &schedule.id,
                        &UpdateScheduleRequest {
                            enabled: Some(next_enabled),
                            ..Default::default()
                        },
                    )) {
                        Ok(updated) => {
                            self.upsert_schedule(updated);
                            let verb = if next_enabled { "Resumed" } else { "Paused" };
                            self.notice = Some(format!("{verb} schedule `{label}`"));
                        }
                        Err(error) => {
                            self.notice = Some(format!("Schedule update failed: {error}"));
                        }
                    }
                }
            }
            KeyCode::Char('d') => {
                if self.focus == Pane::Schedules
                    && let Some(schedule) = self.selected_schedule().cloned()
                {
                    let label = schedules_ui::schedule_display_name(&schedule);
                    if self.confirm_delete_schedule.as_deref() == Some(schedule.id.as_str()) {
                        self.confirm_delete_schedule = None;
                        match runtime.block_on(http.delete_schedule(&schedule.id)) {
                            Ok(_) => {
                                self.remove_schedule(&schedule.id);
                                self.notice = Some(format!("Deleted schedule `{label}`"));
                            }
                            Err(error) => {
                                self.notice = Some(format!("Delete failed: {error}"));
                            }
                        }
                    } else {
                        self.confirm_delete_schedule = Some(schedule.id);
                        self.notice = Some(format!("Press 'd' again to delete schedule `{label}`"));
                    }
                }
            }
            KeyCode::Char('R') => {
                if let Some(flow) = self.selected_flow().cloned() {
                    match runtime.block_on(http.reload_flow(&flow.name, None, false)) {
                        Ok(reply) => {
                            if let Some(updated) = reply.info {
                                self.upsert_flow(*updated);
                            }
                            self.notice = Some(
                                reply
                                    .warning
                                    .unwrap_or_else(|| format!("Reloaded flow `{}`", flow.name)),
                            );
                        }
                        Err(error) => {
                            self.notice = Some(format!("Reload failed: {error}"));
                        }
                    }
                }
            }
            KeyCode::Char('C') => {
                if let Some(flow) = self.selected_flow().cloned() {
                    if flow.definition.is_none() {
                        self.notice = Some(format!(
                            "Flow `{}` has no definition to recompile",
                            flow.name
                        ));
                    } else {
                        match runtime.block_on(http.reload_flow(&flow.name, None, true)) {
                            Ok(reply) => {
                                if let Some(updated) = reply.info {
                                    self.upsert_flow(*updated);
                                }
                                self.notice = Some(reply.warning.unwrap_or_else(|| {
                                    format!("Recompiled and reloaded `{}`", flow.name)
                                }));
                            }
                            Err(error) => {
                                self.notice = Some(format!("Recompile failed: {error}"));
                            }
                        }
                    }
                }
            }
            KeyCode::Char('x') => {
                if self.focus == Pane::Runs
                    && let Some(run) = self.selected_run().cloned()
                {
                    if run.state.is_terminal() {
                        self.notice =
                            Some(format!("Run `{}` already finished", short_id(&run.run_id)));
                    } else {
                        match runtime.block_on(http.cancel_run(&run.run_id)) {
                            Ok(updated) => {
                                let short = short_id(&updated.run_id).to_owned();
                                self.upsert_run(updated);
                                self.notice = Some(format!("Cancellation requested for {short}"));
                            }
                            Err(error) => {
                                self.notice = Some(format!("Cancel failed: {error}"));
                            }
                        }
                    }
                }
            }
            KeyCode::Char('g') => {
                self.refresh(runtime, http);
            }
            _ => {}
        }
        false
    }

    fn draw<B: ratatui::backend::Backend>(
        &self,
        terminal: &mut Terminal<B>,
    ) -> Result<(), B::Error> {
        let now_ms = schedules_ui::now_unix_ms();
        terminal.draw(|frame| {
            let full = frame.area();
            let [bar_area, body_area] =
                Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(full);
            self.render_status_bar(frame, bar_area);

            if body_area.width >= 88 {
                let [left_area, right_area] =
                    Layout::horizontal([Constraint::Percentage(42), Constraint::Percentage(58)])
                        .areas(body_area);
                let [flows_area, details_area] =
                    Layout::vertical([Constraint::Percentage(52), Constraint::Percentage(48)])
                        .areas(left_area);
                let [runs_area, schedules_area] =
                    Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)])
                        .areas(right_area);

                self.render_flows_pane(frame, flows_area);
                self.render_details_pane(frame, details_area, now_ms);
                self.render_runs_pane(frame, runs_area);
                self.render_schedules_pane(frame, schedules_area, now_ms);
            } else {
                let [flows_area, details_area, runs_area, schedules_area] = Layout::vertical([
                    Constraint::Percentage(28),
                    Constraint::Percentage(26),
                    Constraint::Percentage(23),
                    Constraint::Percentage(23),
                ])
                .areas(body_area);

                self.render_flows_pane(frame, flows_area);
                self.render_details_pane(frame, details_area, now_ms);
                self.render_runs_pane(frame, runs_area);
                self.render_schedules_pane(frame, schedules_area, now_ms);
            }
            self.selection.borrow_mut().capture_and_highlight(frame);
        })?;
        Ok(())
    }

    fn render_status_bar(&self, frame: &mut Frame, area: Rect) {
        let (dot, dot_color, conn_text) = match &self.connection {
            ConnectionState::Connected => ("●", Color::Green, "Connected".to_owned()),
            ConnectionState::Connecting => ("◌", Color::Yellow, "Connecting...".to_owned()),
            ConnectionState::Reconnecting { attempt, .. } => {
                ("◌", Color::Yellow, format!("Reconnecting (#{attempt})..."))
            }
            ConnectionState::Disconnected { detail } => {
                ("✕", Color::Red, format!("Disconnected: {detail}"))
            }
        };
        let active_runs = self.active_run_count();
        let active_schedules = schedules_ui::active_schedule_count(&self.schedules);
        let summary = format!(
            "[{conn_text}] · multi-flow ({} flows · {active_runs} active · {active_schedules}/{} schedules)",
            self.flows.len(),
            self.schedules.len()
        );
        let mut spans = vec![
            Span::styled(format!(" {dot} "), Style::default().fg(dot_color)),
            Span::styled(
                format!("{} ", self.endpoint_label),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::raw(summary),
        ];
        if let Some(notice) = &self.notice {
            spans.push(Span::styled(
                format!(" · {notice}"),
                Style::default().fg(Color::Yellow),
            ));
        } else {
            let hint = match self.focus {
                Pane::Schedules => {
                    " · [Enter]Open [p]Pause/Resume [d]Delete [Tab]Pane [g]Refresh [q]Detach"
                }
                Pane::Flows | Pane::Runs => {
                    " · [Enter]Open [Tab]Pane [R]Reload [C]Recompile [x]Cancel [g]Refresh [q]Detach"
                }
            };
            spans.push(Span::styled(hint, Style::default().fg(Color::DarkGray)));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::default().bg(Color::Rgb(28, 30, 38))),
            area,
        );
    }

    fn render_flows_pane(&self, frame: &mut Frame, area: Rect) {
        let focused = self.focus == Pane::Flows;
        let border_style = if focused {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let block = Block::default()
            .title(format!(" Flows ({}) ", self.flows.len()))
            .borders(Borders::ALL)
            .border_style(border_style);

        if self.flows.is_empty() {
            let empty = Paragraph::new(vec![
                Line::from("No flows registered on this server yet."),
                Line::default(),
                Line::styled(
                    "Register flows via `mf serve --flow ...` or POST /api/v1/flows.",
                    Style::default().fg(Color::DarkGray),
                ),
                Line::styled(
                    "New flows will appear here automatically.",
                    Style::default().fg(Color::DarkGray),
                ),
            ])
            .block(block)
            .wrap(Wrap { trim: false });
            frame.render_widget(empty, area);
            return;
        }

        let items: Vec<ListItem> = self
            .flows
            .iter()
            .map(|flow| {
                let (kind_tag, kind_color) = match flow.kind {
                    FlowKind::Workflow => ("[wf]  ", Color::Cyan),
                    FlowKind::Chat => ("[chat]", Color::Magenta),
                };
                let mut spans = vec![
                    Span::styled(kind_tag, Style::default().fg(kind_color)),
                    Span::raw(" "),
                    Span::styled(
                        flow.name.clone(),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                ];
                match flow.kind {
                    FlowKind::Workflow => {
                        let (active, total) = self.flow_run_counts(&flow.name);
                        if active > 0 {
                            spans.push(Span::styled(
                                format!("  {active} running"),
                                Style::default().fg(Color::Green),
                            ));
                        } else if total > 0 {
                            spans.push(Span::styled(
                                format!("  {total} runs"),
                                Style::default().fg(Color::DarkGray),
                            ));
                        } else {
                            spans
                                .push(Span::styled("  idle", Style::default().fg(Color::DarkGray)));
                        }
                        if flow.workflow.as_ref().is_some_and(|w| w.autostart) {
                            spans.push(Span::styled(
                                "  [autostart]",
                                Style::default().fg(Color::Yellow),
                            ));
                        }
                    }
                    FlowKind::Chat => {
                        if let Some(chat) = &flow.chat {
                            let label = if let Some(model) = &chat.active_model {
                                format!("  {model}")
                            } else if chat.loading_default_model {
                                "  loading model...".to_owned()
                            } else {
                                format!("  profile:{}", chat.profile)
                            };
                            spans.push(Span::styled(label, Style::default().fg(Color::DarkGray)));
                        }
                    }
                }
                ListItem::new(Line::from(spans))
            })
            .collect();

        let mut state = ListState::default();
        state.select(Some(self.selected_flow));
        let highlight = if focused {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default().bg(Color::Rgb(40, 44, 54))
        };
        let list = List::new(items).block(block).highlight_style(highlight);
        frame.render_stateful_widget(list, area, &mut state);
    }

    fn render_details_pane(&self, frame: &mut Frame, area: Rect, now_ms: i64) {
        if self.focus == Pane::Schedules {
            let block = Block::default()
                .title(" Schedule Details ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray));

            let Some(schedule) = self.selected_schedule() else {
                frame.render_widget(
                    Paragraph::new("Select a schedule to inspect its details.").block(block),
                    area,
                );
                return;
            };

            let mut lines = schedules_ui::schedule_detail_lines(schedule, now_ms);
            if self.confirm_delete_schedule.as_deref() == Some(schedule.id.as_str()) {
                lines.push(Line::default());
                lines.push(Line::styled(
                    format!(
                        "Press 'd' again to delete schedule `{}`.",
                        schedules_ui::schedule_display_name(schedule)
                    ),
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ));
            }
            frame.render_widget(
                Paragraph::new(lines)
                    .block(block)
                    .wrap(Wrap { trim: false }),
                area,
            );
            return;
        }

        let block = Block::default()
            .title(" Flow Details ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray));

        let Some(flow) = self.selected_flow() else {
            frame.render_widget(
                Paragraph::new("Select a flow to inspect its details.").block(block),
                area,
            );
            return;
        };

        let mut lines = vec![
            detail_line("Name", &flow.name),
            detail_line(
                "Kind",
                match flow.kind {
                    FlowKind::Workflow => "workflow",
                    FlowKind::Chat => "chat",
                },
            ),
            detail_line("Workflow ID", short_workflow_id(&flow.workflow_id)),
            detail_line("Executable", &flow.executable),
        ];
        if let Some(def) = &flow.definition {
            lines.push(detail_line("Definition", def));
        }
        if let Some(wf) = &flow.workflow {
            let mode = if wf.streaming { "streaming" } else { "finite" };
            let (active, total) = self.flow_run_counts(&flow.name);
            lines.push(detail_line(
                "Execution",
                &format!(
                    "{mode} · max_concurrent={} · runs={active} active / {total} total",
                    wf.max_concurrent_runs
                ),
            ));
            if wf.autostart {
                lines.push(detail_line(
                    "Autostart",
                    &format!(
                        "enabled (restart: {})",
                        restart_policy_label(wf.restart_policy)
                    ),
                ));
            }
            if !wf.configured_ports.is_empty() {
                let ports = wf
                    .configured_ports
                    .iter()
                    .map(|p| {
                        if p.secret {
                            format!("{}=[secret]", p.name)
                        } else {
                            p.name.clone()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                lines.push(detail_line("Defaults", &ports));
            }
        }
        if let Some(chat) = &flow.chat {
            lines.push(detail_line("Profile", &chat.profile));
            let model_str = match (&chat.active_model, chat.active_context_window) {
                (Some(model), Some(win)) => format!("{model} (context {win})"),
                (Some(model), None) => model.clone(),
                (None, _) if chat.loading_default_model => "discovering default...".to_owned(),
                (None, _) => "(none)".to_owned(),
            };
            lines.push(detail_line("Model", &model_str));
            lines.push(detail_line(
                "Features",
                &format!(
                    "steering={} · model_selection={}",
                    yes_no(chat.supports_steering),
                    yes_no(chat.supports_model_selection)
                ),
            ));
        }

        let (sched_active, sched_total) = self.flow_schedule_counts(&flow.name);
        if sched_total > 0 {
            lines.push(detail_line(
                "Schedules",
                &format!("{sched_active} active / {sched_total} total"),
            ));
        }

        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false }),
            area,
        );
    }

    fn render_schedules_pane(&self, frame: &mut Frame, area: Rect, now_ms: i64) {
        let focused = self.focus == Pane::Schedules;
        let border_style = if focused {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let active = schedules_ui::active_schedule_count(&self.schedules);
        let block = Block::default()
            .title(format!(
                " Schedules ({active} active / {}) ",
                self.schedules.len()
            ))
            .borders(Borders::ALL)
            .border_style(border_style);

        if self.schedules.is_empty() {
            frame.render_widget(
                Paragraph::new("No schedules configured yet.").block(block),
                area,
            );
            return;
        }

        let items: Vec<ListItem> = self
            .schedules
            .iter()
            .map(|schedule| schedules_ui::schedule_list_item(schedule, now_ms, true))
            .collect();

        let mut state = ListState::default();
        state.select(Some(self.selected_schedule));
        let highlight = if focused {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default().bg(Color::Rgb(40, 44, 54))
        };
        let list = List::new(items).block(block).highlight_style(highlight);
        frame.render_stateful_widget(list, area, &mut state);
    }

    fn render_runs_pane(&self, frame: &mut Frame, area: Rect) {
        let focused = self.focus == Pane::Runs;
        let border_style = if focused {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let block = Block::default()
            .title(format!(" Recent Workflow Runs ({}) ", self.runs.len()))
            .borders(Borders::ALL)
            .border_style(border_style);

        if self.runs.is_empty() {
            frame.render_widget(
                Paragraph::new("No workflow runs recorded yet.").block(block),
                area,
            );
            return;
        }

        let items: Vec<ListItem> = self
            .runs
            .iter()
            .map(|run| {
                let flow_label = run.flow.as_deref().unwrap_or("<unknown>");
                let registered = self
                    .flows
                    .iter()
                    .any(|f| f.name == flow_label && f.kind == FlowKind::Workflow);
                let short = short_id(&run.run_id);
                let (state_text, state_color) = match run.state {
                    RunState::Running => ("Running  ", Color::Yellow),
                    RunState::Succeeded => ("Succeeded", Color::Green),
                    RunState::Failed => ("Failed   ", Color::Red),
                    RunState::Cancelled => ("Cancelled", Color::DarkGray),
                };
                let exit = run
                    .exit_code
                    .map(|c| format!("exit {c}"))
                    .or_else(|| run.signal.map(|s| format!("sig {s}")))
                    .unwrap_or_else(|| "-".into());
                let suffix = if registered { "" } else { " (unregistered)" };
                ListItem::new(Line::from(vec![
                    Span::styled(
                        format!("{flow_label:<14} "),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(format!("{short}  ")),
                    Span::styled(state_text, Style::default().fg(state_color)),
                    Span::raw(format!("  {:>6}ms  {exit}{suffix}", run.elapsed_ms)),
                ]))
            })
            .collect();

        let mut state = ListState::default();
        state.select(Some(self.selected_run));
        let highlight = if focused {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default().bg(Color::Rgb(40, 44, 54))
        };
        let list = List::new(items).block(block).highlight_style(highlight);
        frame.render_stateful_widget(list, area, &mut state);
    }
}

fn detail_line(label: &str, value: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            format!("{label:<12} "),
            Style::default().fg(Color::DarkGray),
        ),
        Span::raw(value.to_owned()),
    ])
}

fn short_id(id: &str) -> &str {
    match id.char_indices().nth(12) {
        Some((idx, _)) => &id[..idx],
        None => id,
    }
}

fn short_workflow_id(id: &str) -> &str {
    match id.char_indices().nth(24) {
        Some((idx, _)) => &id[..idx],
        None => id,
    }
}

fn restart_policy_label(policy: RestartPolicy) -> &'static str {
    match policy {
        RestartPolicy::Never => "never",
        RestartPolicy::OnFailure => "on_failure",
        RestartPolicy::Always => "always",
    }
}

fn yes_no(val: bool) -> &'static str {
    if val { "yes" } else { "no" }
}

fn handle_terminal_event<B: ratatui::backend::Backend>(
    app: &mut MultiFlowDashboard,
    event: Event,
    terminal: &mut Terminal<B>,
    runtime: &tokio::runtime::Runtime,
    http: &HttpClient,
) -> Result<bool, B::Error> {
    match event {
        Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
            if app.selection.borrow().has_selection() {
                let copy_combo = key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('y') | KeyCode::Char('c'));
                let plain_y = !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && key.code == KeyCode::Char('y');
                if copy_combo || plain_y {
                    if let Some(notice) = app.selection.borrow().copy_to(app.clipboard.as_mut()) {
                        app.notice = Some(notice);
                    }
                    return Ok(false);
                }
                if key.code == KeyCode::Esc {
                    app.selection.borrow_mut().clear();
                    return Ok(false);
                }
            }
            if app.handle_key(key, runtime, http) {
                return Ok(true);
            }
        }
        Event::Mouse(mouse) => {
            if app.selection.borrow_mut().handle_mouse(mouse)
                == SelectionMouseOutcome::CopyRequested
                && let Some(notice) = app.selection.borrow().copy_to(app.clipboard.as_mut())
            {
                app.notice = Some(notice);
            }
        }
        Event::Resize(w, h) => {
            terminal.resize(Rect::new(0, 0, w, h))?;
        }
        _ => {}
    }
    Ok(false)
}

/// Run the interactive multi-flow dashboard TUI connected to a `ServerMode::MultiFlow` server.
pub fn run_multi_flow_dashboard(
    config: RemoteConfig,
    server: ServerInfo,
) -> Result<MultiFlowAction, RemoteMultiFlowError> {
    ensure!(
        io::stdin().is_terminal() && io::stderr().is_terminal(),
        TerminalRequiredSnafu
    );
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context(crate::remote::client::RuntimeSnafu)?;
    let http = HttpClient::new(config.endpoint.clone(), config.token.clone())?;
    let ws = WsClientHandle::spawn(
        runtime.handle(),
        config.endpoint.clone(),
        config.token.clone(),
    );
    ws.subscribe_runs();

    let area = terminal_area().context(TerminalSnafu)?;
    let mut app = MultiFlowDashboard::new(config.endpoint.display_label(), &server);
    if let Ok(reply) = runtime.block_on(http.list_schedules(None)) {
        app.set_schedules(reply.schedules);
    }
    let signal = SignalGuard::register().context(TerminalSnafu)?;
    let guard = TerminalGuard::enter().context(TerminalSnafu)?;
    let mut terminal = Terminal::with_options(
        CrosstermBackend::new(Box::new(io::stderr()) as Box<dyn Write>),
        TerminalOptions {
            viewport: Viewport::Fixed(area),
        },
    )
    .context(TerminalSnafu)?;

    let result = (|| -> Result<(), RemoteMultiFlowError> {
        let mut input = crate::input::InputBatcher::default();
        let mut events = Vec::new();
        loop {
            for _ in 0..64 {
                let Some(event) = ws.try_recv() else { break };
                app.handle_remote_event(event);
            }
            if app.needs_refresh {
                app.needs_refresh = false;
                if let Ok(reply) = runtime.block_on(http.list_flows()) {
                    app.set_flows(reply.flows);
                }
                if let Ok(reply) = runtime.block_on(http.list_schedules(None)) {
                    app.set_schedules(reply.schedules);
                }
            }
            if signal.interrupted.swap(false, Ordering::Relaxed) {
                app.action = Some(MultiFlowAction::Detach);
                break;
            }

            app.draw(&mut terminal).context(TerminalSnafu)?;
            input
                .poll_batch(
                    Duration::from_millis(50),
                    || signal.interrupted.load(Ordering::Relaxed),
                    &mut events,
                )
                .context(TerminalSnafu)?;

            let mut should_exit = false;
            for event in events.drain(..) {
                if handle_terminal_event(&mut app, event, &mut terminal, &runtime, &http)
                    .context(TerminalSnafu)?
                {
                    should_exit = true;
                    break;
                }
            }
            if should_exit {
                break;
            }
        }
        Ok(())
    })();

    *terminal.backend_mut() = CrosstermBackend::new(Box::new(io::sink()));
    drop(terminal);
    drop(guard);
    drop(signal);
    drop(ws);
    result?;
    Ok(app.action.unwrap_or(MultiFlowAction::Detach))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::RemoteEndpoint;
    use http_body_util::Full;
    use hyper::{
        Request, Response, StatusCode,
        body::{Bytes, Incoming},
        header::CONTENT_TYPE,
        server::conn::http1,
        service::service_fn,
    };
    use hyper_util::rt::TokioIo;
    use mf_protocol::{
        ErrorCode, ErrorReply, PROTOCOL_VERSION, ReloadDisposition, ServerMode,
        chat::ChatServerInfo,
        flows::{FlowReloadReply, FlowsListReply},
        schedules::{
            DeleteScheduleReply, ScheduleDispatchStatus, ScheduleListReply, ScheduleTarget,
        },
        workflow::{RunsListReply, WorkflowServerInfo},
    };
    use ratatui::backend::TestBackend;
    use std::convert::Infallible;

    fn sample_wf_flow(name: &str, autostart: bool, definition: Option<&str>) -> FlowInfo {
        FlowInfo {
            name: name.into(),
            kind: FlowKind::Workflow,
            executable: format!("/tmp/{name}"),
            definition: definition.map(str::to_owned),
            workflow_id: format!("sha256:{}", "a".repeat(64)),
            description: serde_json::json!({}),
            workflow: Some(WorkflowServerInfo {
                input_schema: serde_json::json!({}),
                configured_ports: vec![],
                max_concurrent_runs: 4,
                streaming: false,
                autostart,
                restart_policy: if autostart {
                    RestartPolicy::OnFailure
                } else {
                    RestartPolicy::Never
                },
            }),
            chat: None,
            registered_at_ms: 100,
        }
    }

    fn sample_chat_flow(name: &str, model: Option<&str>) -> FlowInfo {
        FlowInfo {
            name: name.into(),
            kind: FlowKind::Chat,
            executable: format!("/tmp/{name}"),
            definition: None,
            workflow_id: format!("sha256:{}", "b".repeat(64)),
            description: serde_json::json!({}),
            workflow: None,
            chat: Some(ChatServerInfo {
                profile: name.into(),
                supports_steering: true,
                supports_tool_confirmation: false,
                supports_model_selection: true,
                active_model: model.map(str::to_owned),
                active_context_window: Some(128_000),
                loading_default_model: false,
            }),
            registered_at_ms: 200,
        }
    }

    fn sample_server(flows: Vec<FlowInfo>) -> ServerInfo {
        ServerInfo {
            protocol_version: PROTOCOL_VERSION,
            mode: ServerMode::MultiFlow,
            workflow_name: "miniflow-server".into(),
            workflow_id: String::new(),
            description: serde_json::Value::Null,
            workflow: None,
            chat: None,
            flows: Some(flows),
        }
    }

    fn sample_run(id: &str, flow: &str, state: RunState) -> RunSummary {
        RunSummary {
            run_id: id.into(),
            flow: Some(flow.into()),
            workflow_id: format!("sha256:{}", "a".repeat(64)),
            state,
            created_at_ms: 100,
            finished_at_ms: state.is_terminal().then_some(200),
            elapsed_ms: 100,
            exit_code: matches!(state, RunState::Succeeded).then_some(0),
            signal: None,
            inputs: vec![],
            error: None,
            capture_error: None,
        }
    }

    fn sample_schedule(id: &str, flow: &str, state: ScheduleState) -> ScheduleInfo {
        ScheduleInfo {
            id: id.into(),
            name: Some(format!("Job {id}")),
            flow: flow.into(),
            expr: "@daily 09:00..11:00".into(),
            timezone: Some("UTC".into()),
            enabled: state == ScheduleState::Active,
            state,
            target: if flow == "assistant" {
                ScheduleTarget::Chat {
                    prompt: "Daily digest".into(),
                    session_id: Some("sess-sched".into()),
                    queue_if_busy: true,
                }
            } else {
                ScheduleTarget::Workflow {
                    inputs: serde_json::Map::new(),
                }
            },
            created_at_ms: 500,
            updated_at_ms: 500,
            next_window_start_ms: Some(1_900_000_000_000),
            next_window_end_ms: Some(1_900_003_600_000),
            planned_fire_at_ms: (state == ScheduleState::Active).then_some(1_900_001_000_000),
            last_fire_at_ms: Some(1_899_900_000_000),
            last_run_id: (flow != "assistant").then(|| "run-active".into()),
            last_session_id: (flow == "assistant").then(|| "sess-sched".into()),
            last_turn_id: None,
            last_status: Some(ScheduleDispatchStatus::Dispatched),
            last_error: None,
            run_count: 2,
        }
    }

    fn key_press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn render_screen(app: &MultiFlowDashboard, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        app.draw(&mut terminal).unwrap();
        let buf = terminal.backend().buffer();
        (0..height)
            .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn dashboard_handles_live_events_and_renders_wide_and_narrow_layouts() {
        let server = sample_server(vec![
            sample_chat_flow("zeta", Some("gpt-test")),
            sample_wf_flow("alpha", true, Some("/tmp/alpha.json")),
        ]);
        let mut app = MultiFlowDashboard::new("127.0.0.1:8787".into(), &server);
        // Sorted alphabetically: alpha first, zeta second.
        assert_eq!(app.flows[0].name, "alpha");
        assert_eq!(app.flows[1].name, "zeta");

        app.handle_remote_event(RemoteEvent::Connection(ConnectionState::Connected));
        app.handle_remote_event(RemoteEvent::Message(Box::new(
            WsServerMessage::RunsSnapshot {
                runs: vec![sample_run("run-111122223333", "alpha", RunState::Running)],
            },
        )));
        app.handle_remote_event(RemoteEvent::Message(Box::new(
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::FlowRegistered {
                    flow: Box::new(sample_wf_flow("beta", false, None)),
                },
            },
        )));
        assert_eq!(app.flows.len(), 3);
        assert_eq!(app.selected_flow().unwrap().name, "alpha");

        app.handle_remote_event(RemoteEvent::Message(Box::new(
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::ModelSelected {
                    flow: Some("zeta".into()),
                    model: Some("gpt-updated".into()),
                    context_window: Some(64_000),
                    automatic: false,
                    warning: None,
                },
            },
        )));
        let zeta = app.flows.iter().find(|f| f.name == "zeta").unwrap();
        assert_eq!(
            zeta.chat.as_ref().unwrap().active_model.as_deref(),
            Some("gpt-updated")
        );

        let wide = render_screen(&app, 120, 32);
        assert!(wide.contains("alpha"));
        assert!(wide.contains("beta"));
        assert!(wide.contains("zeta"));
        assert!(wide.contains("[autostart]"));
        assert!(wide.contains("run-11112222"));

        let narrow = render_screen(&app, 70, 28);
        assert!(narrow.contains("alpha"));
        assert!(narrow.contains("Recent Workflow Runs"));

        // Unregistering a flow removes it and preserves valid selection.
        app.handle_remote_event(RemoteEvent::Message(Box::new(
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::FlowUnregistered {
                    name: "beta".into(),
                },
            },
        )));
        assert_eq!(app.flows.len(), 2);

        // Empty server renders helpful empty state.
        let empty = MultiFlowDashboard::new("unix:/tmp/mf.sock".into(), &sample_server(vec![]));
        let empty_screen = render_screen(&empty, 100, 24);
        assert!(empty_screen.contains("No flows registered on this server yet."));
    }

    #[test]
    fn dashboard_navigation_open_reload_cancel_and_refresh() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let addr = runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    tokio::spawn(async move {
                        let service = service_fn(move |req: Request<Incoming>| async move {
                            let path = req.uri().path().to_owned();
                            let query = req.uri().query().unwrap_or("").to_owned();
                            let (status, body) = match (req.method().as_str(), path.as_str()) {
                                ("GET", "/api/v1/flows") => (
                                    StatusCode::OK,
                                    serde_json::to_string(&FlowsListReply {
                                        flows: vec![
                                            sample_wf_flow("alpha", true, Some("/tmp/alpha.json")),
                                            sample_chat_flow("assistant", Some("gpt-4")),
                                        ],
                                    })
                                    .unwrap(),
                                ),
                                ("GET", "/api/v1/runs") => (
                                    StatusCode::OK,
                                    serde_json::to_string(&RunsListReply {
                                        runs: vec![sample_run(
                                            "run-active",
                                            "alpha",
                                            RunState::Running,
                                        )],
                                    })
                                    .unwrap(),
                                ),
                                ("POST", "/api/v1/flows/alpha/reload") => (
                                    StatusCode::OK,
                                    serde_json::to_string(&FlowReloadReply {
                                        flow: "alpha".into(),
                                        disposition: ReloadDisposition::Completed,
                                        info: Some(Box::new(sample_wf_flow(
                                            "alpha",
                                            true,
                                            Some("/tmp/alpha.json"),
                                        ))),
                                        warning: if query.contains("recompile=true") {
                                            Some("recompiled ok".into())
                                        } else {
                                            None
                                        },
                                    })
                                    .unwrap(),
                                ),
                                ("POST", "/api/v1/runs/run-active/cancel") => (
                                    StatusCode::OK,
                                    serde_json::to_string(&sample_run(
                                        "run-active",
                                        "alpha",
                                        RunState::Cancelled,
                                    ))
                                    .unwrap(),
                                ),
                                ("GET", "/api/v1/schedules") => (
                                    StatusCode::OK,
                                    serde_json::to_string(&ScheduleListReply {
                                        server_time_ms: 1_000,
                                        schedules: vec![
                                            sample_schedule(
                                                "sched-wf",
                                                "alpha",
                                                ScheduleState::Active,
                                            ),
                                            sample_schedule(
                                                "sched-chat",
                                                "assistant",
                                                ScheduleState::Paused,
                                            ),
                                        ],
                                    })
                                    .unwrap(),
                                ),
                                ("PATCH", "/api/v1/schedules/sched-wf") => (
                                    StatusCode::OK,
                                    serde_json::to_string(&sample_schedule(
                                        "sched-wf",
                                        "alpha",
                                        ScheduleState::Paused,
                                    ))
                                    .unwrap(),
                                ),
                                ("DELETE", "/api/v1/schedules/sched-wf") => (
                                    StatusCode::OK,
                                    serde_json::to_string(&DeleteScheduleReply {
                                        id: "sched-wf".into(),
                                        removed: true,
                                    })
                                    .unwrap(),
                                ),
                                _ => (
                                    StatusCode::NOT_FOUND,
                                    serde_json::to_string(&ErrorReply {
                                        code: ErrorCode::NotFound,
                                        message: format!("unknown {path}"),
                                    })
                                    .unwrap(),
                                ),
                            };
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(status)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        });
                        let _ = http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), service)
                            .await;
                    });
                }
            });
            addr
        });

        let endpoint = RemoteEndpoint::parse(&format!("http://{addr}")).unwrap();
        let http = HttpClient::new(endpoint, None).unwrap();
        let mut app = MultiFlowDashboard::new(
            addr.to_string(),
            &sample_server(vec![
                sample_wf_flow("alpha", true, Some("/tmp/alpha.json")),
                sample_chat_flow("assistant", Some("gpt-4")),
            ]),
        );

        // Refresh fetches flows, runs, and schedules.
        assert!(!app.handle_key(key_press(KeyCode::Char('g')), &runtime, &http));
        assert_eq!(app.flows.len(), 2);
        assert_eq!(app.runs.len(), 1);
        assert_eq!(app.schedules.len(), 2);

        // Reload and recompile selected workflow flow.
        assert!(!app.handle_key(key_press(KeyCode::Char('R')), &runtime, &http));
        assert_eq!(app.notice.as_deref(), Some("Reloaded flow `alpha`"));
        assert!(!app.handle_key(key_press(KeyCode::Char('C')), &runtime, &http));
        assert_eq!(app.notice.as_deref(), Some("recompiled ok"));

        // Move down to chat flow and open it.
        assert!(!app.handle_key(key_press(KeyCode::Down), &runtime, &http));
        assert_eq!(app.selected_flow().unwrap().name, "assistant");
        // Recompile on a flow without definition reports clear notice.
        assert!(!app.handle_key(key_press(KeyCode::Char('C')), &runtime, &http));
        assert!(app.notice.as_deref().unwrap().contains("no definition"));
        assert!(app.handle_key(key_press(KeyCode::Enter), &runtime, &http));
        assert!(matches!(
            app.action,
            Some(MultiFlowAction::OpenChat { ref flow, session_id: None }) if flow.name == "assistant"
        ));

        // Reset action, switch to Runs pane, cancel active run, then open it.
        app.action = None;
        assert!(!app.handle_key(key_press(KeyCode::Tab), &runtime, &http));
        assert_eq!(app.focus, Pane::Runs);
        assert!(!app.handle_key(key_press(KeyCode::Char('x')), &runtime, &http));
        assert_eq!(app.runs[0].state, RunState::Cancelled);
        assert!(app.handle_key(key_press(KeyCode::Enter), &runtime, &http));
        assert!(matches!(
            app.action,
            Some(MultiFlowAction::OpenWorkflow { ref flow, run_id: Some(ref id) })
                if flow.name == "alpha" && id == "run-active"
        ));

        // Unregistered run flow reports notice instead of exiting.
        app.action = None;
        app.runs
            .insert(0, sample_run("run-orphan", "deleted", RunState::Succeeded));
        app.selected_run = 0;
        assert!(!app.handle_key(key_press(KeyCode::Enter), &runtime, &http));
        assert!(app.action.is_none());
        assert!(app.notice.as_deref().unwrap().contains("not registered"));

        // Tab to Schedules pane, pause/resume, open workflow & chat schedule targets, and delete.
        assert!(!app.handle_key(key_press(KeyCode::Tab), &runtime, &http));
        assert_eq!(app.focus, Pane::Schedules);
        let sched_screen = render_screen(&app, 120, 32);
        assert!(sched_screen.contains("Schedule Details"));
        assert!(sched_screen.contains("Job sched-wf"));
        let narrow_sched = render_screen(&app, 70, 32);
        assert!(narrow_sched.contains("Schedule Details"));

        // Move to chat schedule (alphabetically sched-chat sorts before sched-wf when created_at ties).
        assert_eq!(app.selected_schedule().unwrap().id, "sched-chat");
        // Flow details shows schedule count when Flows is focused.
        app.focus = Pane::Flows;
        let flow_with_sched = render_screen(&app, 120, 32);
        assert!(flow_with_sched.contains("Schedules"));
        app.focus = Pane::Schedules;
        assert!(app.handle_key(key_press(KeyCode::Enter), &runtime, &http));
        assert!(matches!(
            app.action,
            Some(MultiFlowAction::OpenChat { ref flow, session_id: Some(ref sid) })
                if flow.name == "assistant" && sid == "sess-sched"
        ));

        app.action = None;
        assert!(!app.handle_key(key_press(KeyCode::Down), &runtime, &http));
        assert_eq!(app.selected_schedule().unwrap().id, "sched-wf");
        assert!(!app.handle_key(key_press(KeyCode::Up), &runtime, &http));
        assert_eq!(app.selected_schedule().unwrap().id, "sched-chat");
        assert!(!app.handle_key(key_press(KeyCode::Down), &runtime, &http));
        assert_eq!(app.selected_schedule().unwrap().id, "sched-wf");
        // Refresh preserves selected schedule ID.
        app.set_schedules(app.schedules.clone());
        assert_eq!(app.selected_schedule().unwrap().id, "sched-wf");
        // Pause workflow schedule.
        assert!(!app.handle_key(key_press(KeyCode::Char('p')), &runtime, &http));
        assert_eq!(
            app.selected_schedule().unwrap().state,
            ScheduleState::Paused
        );
        // Enter opens its last workflow run.
        assert!(app.handle_key(key_press(KeyCode::Enter), &runtime, &http));
        assert!(matches!(
            app.action,
            Some(MultiFlowAction::OpenWorkflow { ref flow, run_id: Some(ref rid) })
                if flow.name == "alpha" && rid == "run-active"
        ));

        // Two-step delete confirmation for sched-wf (also renders delete warning in details pane).
        app.action = None;
        assert!(!app.handle_key(key_press(KeyCode::Char('d')), &runtime, &http));
        assert_eq!(app.confirm_delete_schedule.as_deref(), Some("sched-wf"));
        let confirm_screen = render_screen(&app, 120, 32);
        assert!(confirm_screen.contains("Press 'd' again"));
        assert!(!app.handle_key(key_press(KeyCode::Char('d')), &runtime, &http));
        assert_eq!(app.schedules.len(), 1);
        assert_eq!(app.schedules[0].id, "sched-chat");

        // Orphan schedule (unregistered flow) sets notice instead of exiting.
        app.upsert_schedule(sample_schedule(
            "sched-orphan",
            "missing",
            ScheduleState::Active,
        ));
        app.selected_schedule = app
            .schedules
            .iter()
            .position(|s| s.id == "sched-orphan")
            .unwrap();
        assert!(!app.handle_key(key_press(KeyCode::Enter), &runtime, &http));
        assert!(app.action.is_none());
        assert!(app.notice.as_deref().unwrap().contains("not registered"));
        app.remove_schedule("sched-orphan");

        // Live schedule WebSocket events create, update, and delete schedules.
        app.handle_remote_event(RemoteEvent::Message(Box::new(
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::ScheduleCreated {
                    schedule: Box::new(sample_schedule(
                        "sched-live",
                        "alpha",
                        ScheduleState::Active,
                    )),
                },
            },
        )));
        assert_eq!(app.schedules.len(), 2);
        app.handle_remote_event(RemoteEvent::Message(Box::new(
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::ScheduleUpdated {
                    schedule: Box::new(sample_schedule(
                        "sched-live",
                        "alpha",
                        ScheduleState::Paused,
                    )),
                },
            },
        )));
        assert_eq!(
            app.schedules
                .iter()
                .find(|s| s.id == "sched-live")
                .unwrap()
                .state,
            ScheduleState::Paused
        );
        app.handle_remote_event(RemoteEvent::Message(Box::new(
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::ScheduleDeleted {
                    id: "sched-live".into(),
                    flow: "alpha".into(),
                },
            },
        )));
        assert_eq!(app.schedules.len(), 1);

        // 'q' detaches cleanly.
        assert!(app.handle_key(key_press(KeyCode::Char('q')), &runtime, &http));
        assert!(matches!(app.action, Some(MultiFlowAction::Detach)));
    }

    #[test]
    fn dashboard_covers_all_events_error_branches_rendering_variants_and_terminal_events() {
        use mf_protocol::{
            BinaryObservationFrame, ObservationFrameKind, ObservationTarget,
            workflow::ConfiguredPort,
        };

        let mut wf_configured = sample_wf_flow("alpha", true, Some("/tmp/alpha.json"));
        wf_configured.workflow_id = "short-id".into();
        if let Some(wf) = wf_configured.workflow.as_mut() {
            wf.streaming = true;
            wf.restart_policy = RestartPolicy::Always;
            wf.configured_ports = vec![
                ConfiguredPort {
                    name: "p.api_key".into(),
                    secret: true,
                    value: None,
                },
                ConfiguredPort {
                    name: "p.url".into(),
                    secret: false,
                    value: Some(serde_json::json!("http://example.test")),
                },
            ];
        }
        let mut wf_never = sample_wf_flow("beta", true, None);
        if let Some(wf) = wf_never.workflow.as_mut() {
            wf.restart_policy = RestartPolicy::Never;
        }
        let mut chat_loading = sample_chat_flow("chat-loading", None);
        if let Some(c) = chat_loading.chat.as_mut() {
            c.loading_default_model = true;
            c.supports_steering = false;
            c.supports_model_selection = false;
        }
        let mut chat_plain = sample_chat_flow("chat-plain", None);
        if let Some(c) = chat_plain.chat.as_mut() {
            c.active_context_window = None;
        }

        let server = sample_server(vec![
            wf_configured.clone(),
            wf_never.clone(),
            chat_loading.clone(),
            chat_plain.clone(),
        ]);
        let mut app = MultiFlowDashboard::new("127.0.0.1:8787".into(), &server);

        // Connection transitions: Connected -> Reconnecting -> Disconnected -> Connected (sets needs_refresh).
        app.handle_remote_event(RemoteEvent::Connection(ConnectionState::Connected));
        assert!(!app.needs_refresh);
        app.handle_remote_event(RemoteEvent::Connection(ConnectionState::Reconnecting {
            attempt: 2,
            detail: "reset".into(),
        }));
        let reconn_screen = render_screen(&app, 120, 28);
        assert!(reconn_screen.contains("Reconnecting (#2)"));
        app.handle_remote_event(RemoteEvent::Connection(ConnectionState::Disconnected {
            detail: "closed".into(),
        }));
        let disc_screen = render_screen(&app, 120, 28);
        assert!(disc_screen.contains("Disconnected: closed"));
        app.handle_remote_event(RemoteEvent::Connection(ConnectionState::Connected));
        assert!(app.needs_refresh);

        // ObservationFrame, RunEvents, GlobalEvents, Error, and Pong.
        app.handle_remote_event(RemoteEvent::ObservationFrame(BinaryObservationFrame {
            kind: ObservationFrameKind::Logs,
            target: ObservationTarget::Run {
                run_id: "r1".into(),
            },
            run_id: "r1".into(),
            obs_seq: 1,
            payload: vec![],
        }));
        app.handle_remote_event(RemoteEvent::Message(Box::new(WsServerMessage::RunEvent {
            event: RunEvent::Created {
                run: sample_run("r-fail", "alpha", RunState::Failed),
            },
        })));
        let mut sig_run = sample_run("r-cancel", "beta", RunState::Cancelled);
        sig_run.signal = Some(15);
        app.handle_remote_event(RemoteEvent::Message(Box::new(WsServerMessage::RunEvent {
            event: RunEvent::Finished { run: sig_run },
        })));
        app.handle_remote_event(RemoteEvent::Message(Box::new(WsServerMessage::RunEvent {
            event: RunEvent::Output {
                run_id: "r-fail".into(),
                stream: mf_protocol::ObservationStream::Stdout,
                text: "hi".into(),
            },
        })));
        app.handle_remote_event(RemoteEvent::Message(Box::new(
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::FlowReloaded {
                    flow: Box::new(wf_configured.clone()),
                    warning: None,
                },
            },
        )));
        app.handle_remote_event(RemoteEvent::Message(Box::new(
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::ModelSelected {
                    flow: Some("chat-plain".into()),
                    model: Some("m1".into()),
                    context_window: None,
                    automatic: false,
                    warning: None,
                },
            },
        )));
        app.handle_remote_event(RemoteEvent::Message(Box::new(
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::ContextWindowUpdated {
                    flow: Some("chat-plain".into()),
                    model: "m1".into(),
                    context_window: Some(32_000),
                },
            },
        )));
        app.handle_remote_event(RemoteEvent::Message(Box::new(
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::WorkflowReloaded {
                    flow: Some("alpha".into()),
                    server: Box::new(crate::remote::flow_to_server_info(&wf_configured)),
                    warning: None,
                },
            },
        )));
        app.handle_remote_event(RemoteEvent::Message(Box::new(
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::WorkflowReloaded {
                    flow: Some("chat-plain".into()),
                    server: Box::new(crate::remote::flow_to_server_info(&chat_plain)),
                    warning: Some("chat reloaded".into()),
                },
            },
        )));
        app.handle_remote_event(RemoteEvent::Message(Box::new(
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::ModelSelected {
                    flow: None,
                    model: None,
                    context_window: None,
                    automatic: true,
                    warning: None,
                },
            },
        )));
        app.handle_remote_event(RemoteEvent::Message(Box::new(WsServerMessage::Error(
            ErrorReply {
                code: ErrorCode::Internal,
                message: "ws err".into(),
            },
        ))));
        assert_eq!(app.notice.as_deref(), Some("ws err"));
        app.handle_remote_event(RemoteEvent::Message(Box::new(WsServerMessage::Pong {
            nonce: 1,
        })));

        // Render details for each flow variant and Runs pane focused.
        for idx in 0..app.flows.len() {
            app.selected_flow = idx;
            let _ = render_screen(&app, 120, 32);
        }
        app.focus = Pane::Runs;
        let runs_screen = render_screen(&app, 120, 32);
        assert!(runs_screen.contains("Failed"));
        assert!(runs_screen.contains("Cancelled"));

        // Exercise HTTP failure paths + remaining key handlers using a closed port.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_addr = dead.local_addr().unwrap();
        drop(dead);
        let dead_http = HttpClient::new(
            RemoteEndpoint::parse(&format!("http://{dead_addr}")).unwrap(),
            None,
        )
        .unwrap();

        // Refresh error.
        app.refresh(&runtime, &dead_http);
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .starts_with("Refresh failed:")
        );

        // Runs pane Up/Down, cancel terminal run, cancel running run with HTTP failure, Tab back.
        assert!(!app.handle_key(key_press(KeyCode::Down), &runtime, &dead_http));
        assert!(!app.handle_key(key_press(KeyCode::Up), &runtime, &dead_http));
        assert!(!app.handle_key(key_press(KeyCode::Char('x')), &runtime, &dead_http));
        assert!(app.notice.as_deref().unwrap().contains("already finished"));
        app.runs
            .insert(0, sample_run("r-live", "alpha", RunState::Running));
        app.selected_run = 0;
        assert!(!app.handle_key(key_press(KeyCode::Char('x')), &runtime, &dead_http));
        assert!(app.notice.as_deref().unwrap().starts_with("Cancel failed:"));
        assert!(!app.handle_key(key_press(KeyCode::Tab), &runtime, &dead_http));
        assert_eq!(app.focus, Pane::Schedules);
        // Empty Schedules pane renders empty details cleanly.
        let empty_sched = render_screen(&app, 120, 32);
        assert!(empty_sched.contains("Select a schedule"));
        // Pause & delete error paths on dead_http.
        app.upsert_schedule(sample_schedule("sched-err", "alpha", ScheduleState::Active));
        assert!(!app.handle_key(key_press(KeyCode::Char('p')), &runtime, &dead_http));
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .starts_with("Schedule update failed:")
        );
        assert!(!app.handle_key(key_press(KeyCode::Char('d')), &runtime, &dead_http));
        assert!(!app.handle_key(key_press(KeyCode::Char('d')), &runtime, &dead_http));
        assert!(app.notice.as_deref().unwrap().starts_with("Delete failed:"));
        app.confirm_delete_schedule = Some("sched-err".into());
        app.remove_schedule("sched-err");
        assert!(app.confirm_delete_schedule.is_none());

        // Exercise full BackTab cycle (Schedules -> Runs -> Flows -> Schedules) and Tab back to Flows.
        assert!(!app.handle_key(key_press(KeyCode::BackTab), &runtime, &dead_http));
        assert_eq!(app.focus, Pane::Runs);
        assert!(!app.handle_key(key_press(KeyCode::BackTab), &runtime, &dead_http));
        assert_eq!(app.focus, Pane::Flows);
        assert!(!app.handle_key(key_press(KeyCode::BackTab), &runtime, &dead_http));
        assert_eq!(app.focus, Pane::Schedules);
        assert!(!app.handle_key(key_press(KeyCode::Tab), &runtime, &dead_http));
        assert_eq!(app.focus, Pane::Flows);

        // Flows pane Up, Reload error, Recompile error, unknown key, Enter opening Workflow flow.
        app.selected_flow = 0;
        assert!(!app.handle_key(key_press(KeyCode::Up), &runtime, &dead_http));
        assert!(!app.handle_key(key_press(KeyCode::Char('R')), &runtime, &dead_http));
        assert!(app.notice.as_deref().unwrap().starts_with("Reload failed:"));
        assert!(!app.handle_key(key_press(KeyCode::Char('C')), &runtime, &dead_http));
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .starts_with("Recompile failed:")
        );
        assert!(!app.handle_key(key_press(KeyCode::Char('z')), &runtime, &dead_http));
        assert!(app.handle_key(key_press(KeyCode::Enter), &runtime, &dead_http));
        assert!(matches!(
            app.action,
            Some(MultiFlowAction::OpenWorkflow { ref flow, run_id: None }) if flow.name == "alpha"
        ));

        // handle_terminal_event covers Resize, FocusGained, release key, and press key.
        let mut terminal = Terminal::with_options(
            TestBackend::new(100, 30),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 100, 30)),
            },
        )
        .unwrap();
        // Viewport drag selection and right-click copy in multi-flow dashboard.
        let copied = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        struct Clip(std::sync::Arc<std::sync::Mutex<Vec<String>>>);
        impl Clipboard for Clip {
            fn copy(&mut self, text: &str) -> Result<(), crate::clipboard::ClipboardError> {
                self.0.lock().unwrap().push(text.to_owned());
                Ok(())
            }
        }
        app.clipboard = Box::new(Clip(std::sync::Arc::clone(&copied)));
        app.draw(&mut terminal).unwrap();
        for kind in [
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Right),
        ] {
            let column = match kind {
                crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left) => 3,
                _ => 11,
            };
            assert!(
                !handle_terminal_event(
                    &mut app,
                    Event::Mouse(crossterm::event::MouseEvent {
                        kind,
                        column,
                        row: 0,
                        modifiers: KeyModifiers::NONE,
                    }),
                    &mut terminal,
                    &runtime,
                    &dead_http,
                )
                .unwrap()
            );
        }
        assert_eq!(copied.lock().unwrap().len(), 1);
        assert!(
            app.notice
                .as_deref()
                .is_some_and(|n| n.starts_with("Copied selection (")),
            "{:?}",
            app.notice
        );
        // Plain 'y' and Ctrl+Y also copy the active selection.
        assert!(
            !handle_terminal_event(
                &mut app,
                Event::Key(key_press(KeyCode::Char('y'))),
                &mut terminal,
                &runtime,
                &dead_http,
            )
            .unwrap()
        );
        assert_eq!(copied.lock().unwrap().len(), 2);
        assert!(
            !handle_terminal_event(
                &mut app,
                Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)),
                &mut terminal,
                &runtime,
                &dead_http,
            )
            .unwrap()
        );
        assert_eq!(copied.lock().unwrap().len(), 3);
        assert!(
            !handle_terminal_event(
                &mut app,
                Event::Key(key_press(KeyCode::Esc)),
                &mut terminal,
                &runtime,
                &dead_http,
            )
            .unwrap()
        );
        assert!(!app.selection.borrow().has_selection());
        assert!(
            !handle_terminal_event(
                &mut app,
                Event::Resize(80, 24),
                &mut terminal,
                &runtime,
                &dead_http,
            )
            .unwrap()
        );
        assert!(
            !handle_terminal_event(
                &mut app,
                Event::FocusGained,
                &mut terminal,
                &runtime,
                &dead_http,
            )
            .unwrap()
        );
        let mut rel = key_press(KeyCode::Char('q'));
        rel.kind = KeyEventKind::Release;
        assert!(
            !handle_terminal_event(
                &mut app,
                Event::Key(rel),
                &mut terminal,
                &runtime,
                &dead_http
            )
            .unwrap()
        );
        assert!(
            handle_terminal_event(
                &mut app,
                Event::Key(key_press(KeyCode::Char('q'))),
                &mut terminal,
                &runtime,
                &dead_http,
            )
            .unwrap()
        );
    }
}
