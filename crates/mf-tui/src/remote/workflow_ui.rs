//! Interactive TUI for local-server and remote Workflow Service observation & run triggering.

use crate::{
    clipboard::{Clipboard, SystemClipboard},
    receiver::ObservationReader,
    remote::{
        AttachMode, ConnectionState, HttpClient, RemoteConfig, RemoteError, RemoteEvent,
        WsClientHandle, client::flow_to_server_info, schedules_ui,
    },
    run::{
        LocalObservation, ObservationView, Presentation, RunError, SignalGuard, TerminalGuard,
        terminal_area,
    },
    selection::{SelectionMouseOutcome, ViewportSelection},
};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use mf_protocol::{
    GlobalEvent, ObservationFrameKind, ObservationStream, ObservationTarget, ServerInfo,
    WsServerMessage,
    flows::FlowInfo,
    schedules::{ScheduleInfo, UpdateScheduleRequest},
    workflow::{ConfiguredPort, RunEvent, RunSummary, StartRunRequest},
};
use mf_runtime::WorkflowInputSchema;
use mf_telemetry::{description::WorkflowDescription, identity::RunId};
use ratatui::{
    Frame, Terminal, TerminalOptions, Viewport,
    backend::CrosstermBackend,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
};
use snafu::{ResultExt, Snafu, ensure};
use std::{
    collections::BTreeMap,
    io::{self, IsTerminal, Write},
    sync::atomic::Ordering,
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteWorkflowOutcome {
    Detach(u8),
    SwitchFlow,
}

#[derive(Debug, Snafu)]
pub enum RemoteWorkflowError {
    #[snafu(transparent)]
    Remote { source: RemoteError },
    #[snafu(transparent)]
    Run { source: RunError },
    #[snafu(display("could not decode workflow description or schema: {source}"))]
    Metadata { source: serde_json::Error },
    #[snafu(display("TUI requires terminal stdin and stderr"))]
    TerminalRequired,
    #[snafu(display("could not interact with terminal: {source}"))]
    Terminal { source: io::Error },
}

#[derive(Clone, Debug)]
struct FormField {
    name: String,
    value_type: String,
    required: bool,
    secret: bool,
    server_configured: bool,
    default_hint: Option<String>,
    value: String,
}

#[derive(Default)]
struct NewRunForm {
    fields: Vec<FormField>,
    selected: usize,
    error: Option<String>,
}

impl NewRunForm {
    fn from_schema(schema: &WorkflowInputSchema, configured: &[ConfiguredPort]) -> Self {
        let configured_map: BTreeMap<&str, &ConfiguredPort> =
            configured.iter().map(|p| (p.name.as_str(), p)).collect();
        let mut fields = Vec::new();
        for (node, ports) in &schema.inputs {
            for (port, spec) in ports {
                let name = format!("{node}.{port}");
                let server = configured_map.get(name.as_str()).copied();
                let default_hint = spec
                    .binding
                    .default
                    .as_ref()
                    .and_then(|v| serde_json::to_string(v).ok());
                let initial_value = server
                    .and_then(|p| p.value.as_ref())
                    .map(format_input_value)
                    .unwrap_or_default();
                fields.push(FormField {
                    name,
                    value_type: format!("{:?}", spec.value_type),
                    required: spec.required,
                    secret: spec.binding.secret,
                    server_configured: server.is_some(),
                    default_hint,
                    value: initial_value,
                });
            }
        }
        Self {
            fields,
            selected: 0,
            error: None,
        }
    }

    fn build_request(&self) -> Result<StartRunRequest, String> {
        let mut inputs = serde_json::Map::new();
        for field in &self.fields {
            let trimmed = field.value.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parsed = if field.value_type == "String" || field.value_type.contains("String") {
                // Accept raw strings cleanly unless explicit JSON object/array/number is needed.
                if field.value_type == "String" {
                    serde_json::Value::String(field.value.clone())
                } else {
                    serde_json::from_str(trimmed)
                        .unwrap_or_else(|_| serde_json::Value::String(field.value.clone()))
                }
            } else {
                serde_json::from_str(trimmed).map_err(|error| {
                    format!(
                        "invalid JSON for `{}` ({}): {error}",
                        field.name, field.value_type
                    )
                })?
            };
            inputs.insert(field.name.clone(), parsed);
        }
        Ok(StartRunRequest { flow: None, inputs })
    }
}

fn format_input_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

enum Modal {
    None,
    RunsPicker {
        selected: usize,
    },
    Schedules {
        selected: usize,
        confirm_delete: Option<String>,
    },
    NewRun(NewRunForm),
}

struct RemoteWorkflowApp {
    mode: AttachMode,
    endpoint_label: String,
    flow_name: Option<String>,
    connection: ConnectionState,
    server: ServerInfo,
    description: WorkflowDescription,
    schema: WorkflowInputSchema,
    configured_ports: Vec<ConfiguredPort>,
    runs: Vec<RunSummary>,
    schedules: Vec<ScheduleInfo>,
    active_run_id: Option<String>,
    subscribed_run_id: Option<String>,
    observation: Option<LocalObservation>,
    detached_reader: ObservationReader,
    view: ObservationView,
    modal: Modal,
    notice: Option<String>,
    observe: bool,
    switch_flow: bool,
    selection: ViewportSelection,
    clipboard: Box<dyn Clipboard>,
}

impl RemoteWorkflowApp {
    #[cfg(test)]
    fn new(
        mode: AttachMode,
        endpoint_label: String,
        server: ServerInfo,
        initial_run_id: Option<String>,
        observe: bool,
    ) -> Result<Self, RemoteWorkflowError> {
        Self::new_with_flow(mode, endpoint_label, server, initial_run_id, observe, None)
    }

    fn new_with_flow(
        mode: AttachMode,
        endpoint_label: String,
        server: ServerInfo,
        initial_run_id: Option<String>,
        observe: bool,
        flow_name: Option<String>,
    ) -> Result<Self, RemoteWorkflowError> {
        let description: WorkflowDescription =
            serde_json::from_value(server.description.clone()).context(MetadataSnafu)?;
        let wf = server.workflow.as_ref();
        let schema: WorkflowInputSchema = wf
            .map(|w| serde_json::from_value(w.input_schema.clone()))
            .transpose()
            .context(MetadataSnafu)?
            .unwrap_or_default();
        let configured_ports = wf.map(|w| w.configured_ports.clone()).unwrap_or_default();
        let view = ObservationView::new(&description)?;
        let detached_reader = ObservationReader::detached(description.clone(), RunId::new())
            .map_err(|source| RunError::Receiver { source })?;

        Ok(Self {
            mode,
            endpoint_label,
            flow_name,
            connection: ConnectionState::Connecting,
            server,
            description,
            schema,
            configured_ports,
            runs: Vec::new(),
            schedules: Vec::new(),
            subscribed_run_id: initial_run_id.clone().filter(|_| observe),
            active_run_id: initial_run_id,
            observation: None,
            detached_reader,
            view,
            modal: Modal::None,
            notice: None,
            observe,
            switch_flow: false,
            selection: ViewportSelection::default(),
            clipboard: Box::new(SystemClipboard),
        })
    }

    fn matches_flow(&self, flow: Option<&str>) -> bool {
        match self.flow_name.as_deref() {
            Some(expected) => flow == Some(expected),
            None => true,
        }
    }

    fn apply_reloaded_server(&mut self, server: ServerInfo, warning: Option<String>) {
        if let Ok(desc) = serde_json::from_value::<WorkflowDescription>(server.description.clone())
        {
            if let Ok(view) = ObservationView::new(&desc) {
                self.view = view;
            }
            if let Ok(reader) = ObservationReader::detached(desc.clone(), RunId::new()) {
                self.detached_reader = reader;
            }
            self.description = desc;
        }
        if let Some(wf) = &server.workflow {
            if let Ok(schema) =
                serde_json::from_value::<WorkflowInputSchema>(wf.input_schema.clone())
            {
                self.schema = schema;
            }
            self.configured_ports = wf.configured_ports.clone();
        }
        self.server = server;
        self.notice = Some(warning.unwrap_or_else(|| "Workflow reloaded on server".into()));
    }

    fn active_run(&self) -> Option<&RunSummary> {
        let id = self.active_run_id.as_deref()?;
        self.runs.iter().find(|r| r.run_id == id)
    }

    fn select_run(&mut self, run_id: String, ws: &WsClientHandle) {
        if let Some(old) = &self.active_run_id
            && old != &run_id
        {
            ws.subscribe_observation(
                ObservationTarget::Run {
                    run_id: old.clone(),
                },
                false,
                None,
            );
        }
        self.active_run_id = Some(run_id.clone());
        self.subscribed_run_id = if self.observe {
            Some(run_id.clone())
        } else {
            None
        };
        self.observation = None;
        self.notice = None;
        if self.observe {
            ws.subscribe_observation(ObservationTarget::Run { run_id }, true, None);
        }
    }

    fn handle_remote_event(&mut self, event: RemoteEvent, ws: &WsClientHandle) {
        match event {
            RemoteEvent::Connection(state) => {
                self.connection = state;
            }
            RemoteEvent::ObservationFrame(frame) => {
                if let ObservationTarget::Run { run_id } = &frame.target
                    && self.active_run_id.as_deref() == Some(run_id.as_str())
                    && let Some(obs) = &self.observation
                {
                    let _ = match frame.kind {
                        ObservationFrameKind::Logs => {
                            obs.reader.ingest_logs_protobuf(&frame.payload)
                        }
                        ObservationFrameKind::Traces => {
                            obs.reader.ingest_traces_protobuf(&frame.payload)
                        }
                    };
                }
            }
            RemoteEvent::Message(msg) => match *msg {
                WsServerMessage::RunsSnapshot { runs } => {
                    self.runs = runs
                        .into_iter()
                        .filter(|r| self.matches_flow(r.flow.as_deref()))
                        .collect();
                    if self.active_run_id.is_none()
                        && let Some(first) = self
                            .runs
                            .iter()
                            .find(|r| !r.state.is_terminal())
                            .or_else(|| self.runs.first())
                    {
                        self.select_run(first.run_id.clone(), ws);
                    } else if let Some(target_id) = self.active_run_id.clone()
                        && self.subscribed_run_id.as_deref() != Some(target_id.as_str())
                        && self.observe
                    {
                        self.subscribed_run_id = Some(target_id.clone());
                        ws.subscribe_observation(
                            ObservationTarget::Run { run_id: target_id },
                            true,
                            None,
                        );
                    }
                }
                WsServerMessage::RunEvent { event } => match event {
                    RunEvent::Created { run } => {
                        if !self.matches_flow(run.flow.as_deref()) {
                            return;
                        }
                        let id = run.run_id.clone();
                        self.upsert_run(run);
                        if self.active_run_id.is_none() {
                            self.select_run(id, ws);
                        }
                    }
                    RunEvent::Updated { run } | RunEvent::Finished { run } => {
                        if !self.matches_flow(run.flow.as_deref()) {
                            return;
                        }
                        self.upsert_run(run);
                    }
                    RunEvent::Output { .. } => {}
                },
                WsServerMessage::ObservationStarted {
                    target: ObservationTarget::Run { run_id },
                    run,
                    description,
                } if self.active_run_id.as_deref() == Some(run_id.as_str()) => {
                    let desc = description
                        .and_then(|val| serde_json::from_value::<WorkflowDescription>(val).ok())
                        .unwrap_or_else(|| self.description.clone());
                    let parsed_run_id =
                        RunId::try_from(run.run_id.clone()).unwrap_or_else(|_| RunId::new());
                    if let Ok(reader) = ObservationReader::detached(desc.clone(), parsed_run_id) {
                        if desc != self.description
                            && let Ok(view) = ObservationView::new(&desc)
                        {
                            self.view = view;
                            self.description = desc;
                        }
                        self.observation = Some(LocalObservation::remote(
                            reader,
                            Duration::from_millis(run.elapsed_ms),
                        ));
                    }
                }
                WsServerMessage::ObservationOutput {
                    target: ObservationTarget::Run { run_id },
                    stream,
                    text,
                    ..
                } if self.active_run_id.as_deref() == Some(run_id.as_str()) => {
                    if matches!(stream, ObservationStream::Stderr)
                        && let Some(obs) = &self.observation
                    {
                        obs.push_stderr(&text);
                    }
                }
                WsServerMessage::ObservationFinished {
                    target: ObservationTarget::Run { run_id },
                    exit_code,
                    signal,
                    elapsed_ms,
                    capture_error,
                    ..
                } if self.active_run_id.as_deref() == Some(run_id.as_str()) => {
                    if let Some(obs) = &self.observation {
                        if let Some(err) = capture_error {
                            obs.set_capture_error(err);
                        }
                        obs.mark_finished(exit_code, signal, Duration::from_millis(elapsed_ms));
                    }
                }
                WsServerMessage::GlobalEvent {
                    event:
                        GlobalEvent::WorkflowReloaded {
                            flow,
                            server,
                            warning,
                        },
                } => {
                    if self.matches_flow(flow.as_deref()) {
                        self.apply_reloaded_server(*server, warning);
                    }
                }
                WsServerMessage::GlobalEvent {
                    event: GlobalEvent::FlowReloaded { flow, warning },
                } => {
                    if self.flow_name.as_deref() == Some(flow.name.as_str()) {
                        let server = flow_to_server_info(&flow);
                        self.apply_reloaded_server(server, warning);
                    }
                }
                WsServerMessage::GlobalEvent {
                    event: GlobalEvent::FlowUnregistered { name },
                } => {
                    if self.flow_name.as_deref() == Some(name.as_str()) {
                        self.notice = Some(format!(
                            "Flow `{name}` unregistered on server; press F to switch flows"
                        ));
                    }
                }
                WsServerMessage::GlobalEvent {
                    event:
                        GlobalEvent::ScheduleCreated { schedule }
                        | GlobalEvent::ScheduleUpdated { schedule },
                } => {
                    if self.matches_flow(Some(&schedule.flow)) {
                        self.upsert_schedule(*schedule);
                    }
                }
                WsServerMessage::GlobalEvent {
                    event: GlobalEvent::ScheduleDeleted { id, flow },
                } => {
                    if self.matches_flow(Some(&flow)) {
                        self.remove_schedule(&id);
                    }
                }
                WsServerMessage::Error(error) => {
                    self.notice = Some(error.message);
                }
                _ => {}
            },
        }
    }

    fn upsert_run(&mut self, run: RunSummary) {
        if let Some(existing) = self.runs.iter_mut().find(|r| r.run_id == run.run_id) {
            *existing = run;
        } else {
            self.runs.insert(0, run);
        }
    }

    fn set_schedules(&mut self, mut schedules: Vec<ScheduleInfo>) {
        schedules_ui::sort_schedules(&mut schedules);
        self.schedules = schedules;
        self.clamp_schedule_modal();
    }

    fn upsert_schedule(&mut self, schedule: ScheduleInfo) {
        schedules_ui::upsert_schedule(&mut self.schedules, schedule);
        self.clamp_schedule_modal();
    }

    fn remove_schedule(&mut self, id: &str) {
        schedules_ui::remove_schedule(&mut self.schedules, id);
        if let Modal::Schedules { confirm_delete, .. } = &mut self.modal
            && confirm_delete.as_deref() == Some(id)
        {
            *confirm_delete = None;
        }
        self.clamp_schedule_modal();
    }

    fn clamp_schedule_modal(&mut self) {
        if let Modal::Schedules { selected, .. } = &mut self.modal {
            if self.schedules.is_empty() {
                *selected = 0;
            } else {
                *selected = (*selected).min(self.schedules.len() - 1);
            }
        }
    }

    fn draw<B: ratatui::backend::Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
    ) -> Result<(), B::Error> {
        let mode = self.mode;
        if mode == AttachMode::LocalEmbedded {
            // Preserve the exact full-screen ObservationView chrome for local `mf run --tui`.
            let obs = self.observation.as_ref();
            let reader = obs.map_or(&self.detached_reader, |o| &o.reader);
            let capture = obs.map_or_else(Default::default, LocalObservation::capture_view);
            let elapsed = obs.map_or(Duration::ZERO, LocalObservation::elapsed);
            let status = obs.and_then(LocalObservation::status);
            self.view.draw_observation(
                terminal,
                reader,
                &capture,
                elapsed,
                status,
                Presentation::Live,
            )?;
            return Ok(());
        }

        terminal.draw(|frame| {
            let full = frame.area();
            let [bar_area, body_area] =
                Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(full);
            self.render_status_bar(frame, bar_area);

            let obs = self.observation.as_ref();
            let reader = obs.map_or(&self.detached_reader, |o| &o.reader);
            let capture = obs.map_or_else(Default::default, LocalObservation::capture_view);
            let elapsed = obs.map_or(Duration::ZERO, LocalObservation::elapsed);
            let status = obs.and_then(LocalObservation::status);
            let presentation = if obs.is_some() {
                Presentation::Live
            } else {
                Presentation::Preview
            };
            self.view.render_observation_in_area(
                frame,
                body_area,
                reader,
                &capture,
                elapsed,
                status,
                presentation,
            );

            match &self.modal {
                Modal::None => {}
                Modal::RunsPicker { selected } => {
                    self.render_runs_picker(frame, full, *selected);
                }
                Modal::Schedules {
                    selected,
                    confirm_delete,
                } => {
                    schedules_ui::render_schedules_modal(
                        frame,
                        full,
                        &self.schedules,
                        *selected,
                        confirm_delete.as_deref(),
                        schedules_ui::now_unix_ms(),
                        false,
                        "Enter: open run · p: pause/resume · d: delete · g: refresh · Esc: close",
                        self.notice.as_deref(),
                    );
                }
                Modal::NewRun(form) => {
                    render_new_run_modal(frame, full, form);
                }
            }
            self.selection.capture_and_highlight(frame);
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
        let run_label = match self.active_run() {
            Some(run) => {
                let short: String = run.run_id.chars().take(8).collect();
                format!("run:{short} ({:?})", run.state)
            }
            None => "standby".into(),
        };
        let flow_label = match &self.flow_name {
            Some(name) => format!("flow:{name}"),
            None => self.server.workflow_name.clone(),
        };
        let mut spans = vec![
            Span::styled(format!(" {dot} "), Style::default().fg(dot_color)),
            Span::styled(
                format!("{} ", self.endpoint_label),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!("[{conn_text}] · {flow_label} · {run_label}")),
        ];
        if let Some(notice) = &self.notice {
            spans.push(Span::styled(
                format!(" · {notice}"),
                Style::default().fg(Color::Yellow),
            ));
        } else {
            let shortcuts = if self.flow_name.is_some() {
                " · [F]Flows [r]Runs [s]Schedules [n]New [R]Reload [x]Cancel [q]Detach"
            } else {
                " · [r]Runs [s]Schedules [n]New [R]Reload [x]Cancel [q]Detach"
            };
            spans.push(Span::styled(
                shortcuts,
                Style::default().fg(Color::DarkGray),
            ));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::default().bg(Color::Rgb(28, 30, 38))),
            area,
        );
    }

    fn render_runs_picker(&self, frame: &mut Frame, area: Rect, selected: usize) {
        let popup = centered_rect(area, 76, 60);
        frame.render_widget(Clear, popup);
        let items: Vec<ListItem> = if self.runs.is_empty() {
            vec![ListItem::new(
                "No runs yet. Press 'n' to trigger a new run.",
            )]
        } else {
            self.runs
                .iter()
                .map(|run| {
                    let short: String = run.run_id.chars().take(12).collect();
                    let active_mark = if self.active_run_id.as_deref() == Some(run.run_id.as_str())
                    {
                        "* "
                    } else {
                        "  "
                    };
                    let exit = run
                        .exit_code
                        .map(|c| format!("exit {c}"))
                        .or_else(|| run.signal.map(|s| format!("sig {s}")))
                        .unwrap_or_else(|| "-".into());
                    ListItem::new(format!(
                        "{active_mark}{short}  {:<10}  {:>6}ms  {exit}",
                        format!("{:?}", run.state),
                        run.elapsed_ms
                    ))
                })
                .collect()
        };
        let mut state = ListState::default();
        if !self.runs.is_empty() {
            state.select(Some(selected.min(self.runs.len() - 1)));
        }
        let list = List::new(items)
            .block(
                Block::default()
                    .title(" Runs (Enter: attach · n: new · Esc: close) ")
                    .borders(Borders::ALL),
            )
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
        frame.render_stateful_widget(list, popup, &mut state);
    }
}

fn render_new_run_modal(frame: &mut Frame, area: Rect, form: &NewRunForm) {
    let popup = centered_rect(area, 80, 72);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .title(" Start New Run (Up/Down: field · Enter: run · Esc: cancel) ")
        .borders(Borders::ALL);
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let mut lines = Vec::new();
    if form.fields.is_empty() {
        lines.push(Line::from(
            "This workflow declares no startup inputs. Press Enter to start a run.",
        ));
    } else {
        for (idx, field) in form.fields.iter().enumerate() {
            let focused = idx == form.selected;
            let req = if field.required { "*" } else { "" };
            let badge = if field.secret && field.server_configured {
                " [secret configured on server]"
            } else if field.server_configured {
                " [server default]"
            } else if let Some(def) = &field.default_hint {
                // Keep short default hint inline.
                if def.len() <= 24 {
                    ""
                } else {
                    " [has default]"
                }
            } else {
                ""
            };
            let display_val = if field.secret && !field.value.is_empty() {
                "•".repeat(field.value.chars().count())
            } else if field.value.is_empty() {
                field
                    .default_hint
                    .as_deref()
                    .map(|d| format!("({d})"))
                    .unwrap_or_default()
            } else {
                field.value.clone()
            };
            let prefix = if focused { "> " } else { "  " };
            let style = if focused {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            lines.push(Line::styled(
                format!(
                    "{prefix}{}{req} ({}){badge}: {display_val}",
                    field.name, field.value_type
                ),
                style,
            ));
        }
    }
    if let Some(err) = &form.error {
        lines.push(Line::default());
        lines.push(Line::styled(
            format!("Error: {err}"),
            Style::default().fg(Color::Red),
        ));
    }
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn centered_rect(area: Rect, percent_x: u16, percent_y: u16) -> Rect {
    let vert = Layout::vertical([
        Constraint::Percentage((100 - percent_y) / 2),
        Constraint::Percentage(percent_y),
        Constraint::Percentage((100 - percent_y) / 2),
    ])
    .split(area);
    Layout::horizontal([
        Constraint::Percentage((100 - percent_x) / 2),
        Constraint::Percentage(percent_x),
        Constraint::Percentage((100 - percent_x) / 2),
    ])
    .split(vert[1])[1]
}

/// Run the interactive Workflow Service TUI connected to a local or remote `mf` server.
pub fn run_remote_workflow(
    config: RemoteConfig,
    server: ServerInfo,
    mode: AttachMode,
    initial_run_id: Option<String>,
) -> Result<u8, RemoteWorkflowError> {
    match run_remote_workflow_inner(config, server, mode, initial_run_id, None)? {
        RemoteWorkflowOutcome::Detach(code) => Ok(code),
        RemoteWorkflowOutcome::SwitchFlow => Ok(0),
    }
}

/// Run the interactive Workflow Service TUI scoped to a specific flow on a multi-flow server.
pub fn run_remote_workflow_flow(
    config: RemoteConfig,
    flow: &FlowInfo,
    mode: AttachMode,
    initial_run_id: Option<String>,
) -> Result<RemoteWorkflowOutcome, RemoteWorkflowError> {
    let server = flow_to_server_info(flow);
    run_remote_workflow_inner(
        config,
        server,
        mode,
        initial_run_id,
        Some(flow.name.clone()),
    )
}

fn run_remote_workflow_inner(
    config: RemoteConfig,
    server: ServerInfo,
    mode: AttachMode,
    initial_run_id: Option<String>,
    flow_name: Option<String>,
) -> Result<RemoteWorkflowOutcome, RemoteWorkflowError> {
    ensure!(
        io::stdin().is_terminal() && io::stderr().is_terminal(),
        TerminalRequiredSnafu
    );
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context(crate::remote::client::RuntimeSnafu)?;
    let http = {
        let base = HttpClient::new(config.endpoint.clone(), config.token.clone())?;
        match &flow_name {
            Some(name) => base.with_flow(name.clone()),
            None => base,
        }
    };
    let ws = WsClientHandle::spawn(
        runtime.handle(),
        config.endpoint.clone(),
        config.token.clone(),
    );
    ws.subscribe_runs();
    if let Some(run_id) = &initial_run_id
        && config.observe
    {
        ws.subscribe_observation(
            ObservationTarget::Run {
                run_id: run_id.clone(),
            },
            true,
            None,
        );
    }

    let area = terminal_area().context(TerminalSnafu)?;
    let mut app = RemoteWorkflowApp::new_with_flow(
        mode,
        config.endpoint.display_label(),
        server,
        initial_run_id,
        config.observe,
        flow_name,
    )?;
    if mode == AttachMode::RemoteAttach
        && let Ok(reply) = runtime.block_on(http.list_schedules(None))
    {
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

    let result = (|| -> Result<(), RemoteWorkflowError> {
        let mut input = crate::input::InputBatcher::default();
        let mut events = Vec::new();
        loop {
            for _ in 0..64 {
                let Some(event) = ws.try_recv() else { break };
                app.handle_remote_event(event, &ws);
            }
            if signal.interrupted.swap(false, Ordering::Relaxed)
                && handle_interrupt(&app, &runtime, &http)
            {
                break;
            }

            app.draw(&mut terminal).context(TerminalSnafu)?;
            input
                .poll_batch(
                    app.view.frame_wait(Duration::from_millis(50)),
                    || signal.interrupted.load(Ordering::Relaxed),
                    &mut events,
                )
                .context(TerminalSnafu)?;

            let mut should_exit = false;
            for event in events.drain(..) {
                if handle_terminal_event(&mut app, event, &mut terminal, &runtime, &http, &ws)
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
    if app.switch_flow {
        Ok(RemoteWorkflowOutcome::SwitchFlow)
    } else {
        Ok(RemoteWorkflowOutcome::Detach(0))
    }
}

fn handle_key(
    app: &mut RemoteWorkflowApp,
    key: KeyEvent,
    runtime: &tokio::runtime::Runtime,
    http: &HttpClient,
    ws: &WsClientHandle,
) -> bool {
    match &mut app.modal {
        Modal::RunsPicker { selected } => {
            match key.code {
                KeyCode::Esc | KeyCode::Char('r') => app.modal = Modal::None,
                KeyCode::Up | KeyCode::Char('k') => *selected = selected.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => {
                    if !app.runs.is_empty() {
                        *selected = (*selected + 1).min(app.runs.len() - 1);
                    }
                }
                KeyCode::Char('n') => {
                    app.modal =
                        Modal::NewRun(NewRunForm::from_schema(&app.schema, &app.configured_ports));
                }
                KeyCode::Enter => {
                    if let Some(run) = app.runs.get(*selected) {
                        let id = run.run_id.clone();
                        app.modal = Modal::None;
                        app.select_run(id, ws);
                    }
                }
                _ => {}
            }
            return false;
        }
        Modal::Schedules {
            selected,
            confirm_delete,
        } => {
            if key.code != KeyCode::Char('d') {
                *confirm_delete = None;
            }
            match key.code {
                KeyCode::Esc | KeyCode::Char('s') => app.modal = Modal::None,
                KeyCode::Up | KeyCode::Char('k') => *selected = selected.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => {
                    if !app.schedules.is_empty() {
                        *selected = (*selected + 1).min(app.schedules.len() - 1);
                    }
                }
                KeyCode::Char('g') => match runtime.block_on(http.list_schedules(None)) {
                    Ok(reply) => {
                        app.set_schedules(reply.schedules);
                        app.notice = Some("Refreshed schedules".into());
                    }
                    Err(error) => {
                        app.notice = Some(format!("Schedule refresh failed: {error}"));
                    }
                },
                KeyCode::Char('p') => {
                    let idx = *selected;
                    if let Some(schedule) = app.schedules.get(idx).cloned() {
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
                                app.upsert_schedule(updated);
                                let verb = if next_enabled { "Resumed" } else { "Paused" };
                                app.notice = Some(format!("{verb} schedule `{label}`"));
                            }
                            Err(error) => {
                                app.notice = Some(format!("Schedule update failed: {error}"));
                            }
                        }
                    }
                }
                KeyCode::Char('d') => {
                    let idx = *selected;
                    if let Some(schedule) = app.schedules.get(idx).cloned() {
                        let label = schedules_ui::schedule_display_name(&schedule);
                        if confirm_delete.as_deref() == Some(schedule.id.as_str()) {
                            *confirm_delete = None;
                            match runtime.block_on(http.delete_schedule(&schedule.id)) {
                                Ok(_) => {
                                    app.remove_schedule(&schedule.id);
                                    app.notice = Some(format!("Deleted schedule `{label}`"));
                                }
                                Err(error) => {
                                    app.notice = Some(format!("Delete failed: {error}"));
                                }
                            }
                        } else {
                            *confirm_delete = Some(schedule.id);
                            app.notice =
                                Some(format!("Press 'd' again to delete schedule `{label}`"));
                        }
                    }
                }
                KeyCode::Enter => {
                    let idx = *selected;
                    if let Some(schedule) = app.schedules.get(idx).cloned() {
                        if let Some(run_id) = schedule.last_run_id {
                            app.modal = Modal::None;
                            app.select_run(run_id, ws);
                        } else {
                            app.notice = Some(format!(
                                "Schedule `{}` has not dispatched a run yet",
                                schedules_ui::schedule_display_name(&schedule)
                            ));
                        }
                    }
                }
                _ => {}
            }
            return false;
        }
        Modal::NewRun(form) => {
            match key.code {
                KeyCode::Esc => app.modal = Modal::None,
                KeyCode::Up | KeyCode::BackTab => {
                    form.selected = form.selected.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Tab => {
                    if !form.fields.is_empty() {
                        form.selected = (form.selected + 1).min(form.fields.len() - 1);
                    }
                }
                KeyCode::Backspace => {
                    if let Some(field) = form.fields.get_mut(form.selected) {
                        field.value.pop();
                    }
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Some(field) = form.fields.get_mut(form.selected) {
                        field.value.push(c);
                    }
                }
                KeyCode::Enter => match form.build_request() {
                    Ok(request) => match runtime.block_on(http.start_run(&request)) {
                        Ok(reply) => {
                            let id = reply.run.run_id.clone();
                            app.upsert_run(reply.run);
                            app.modal = Modal::None;
                            app.select_run(id, ws);
                        }
                        Err(error) => {
                            form.error = Some(error.to_string());
                        }
                    },
                    Err(message) => form.error = Some(message),
                },
                _ => {}
            }
            return false;
        }
        Modal::None => {}
    }

    let ctrl_c = key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
    if app.mode == AttachMode::LocalEmbedded {
        let finished = app.active_run().is_some_and(|r| r.state.is_terminal())
            || app
                .observation
                .as_ref()
                .is_some_and(|o| o.status().is_some());
        if ctrl_c {
            if finished {
                return true;
            }
            if let Some(run_id) = app.active_run_id.as_deref() {
                let _ = runtime.block_on(http.cancel_run(run_id));
            }
            return false;
        }
        if matches!(key.code, KeyCode::Char('q') | KeyCode::Enter)
            && !app.view.help_visible()
            && finished
        {
            return true;
        }
        if key.code == KeyCode::Esc && !app.view.has_open_panel() && finished {
            return true;
        }
    } else {
        if ctrl_c || (key.code == KeyCode::Char('q') && !app.view.help_visible()) {
            return true;
        }
        match key.code {
            KeyCode::Char('F') if !app.view.help_visible() && app.flow_name.is_some() => {
                app.switch_flow = true;
                return true;
            }
            KeyCode::Char('r') if !app.view.help_visible() => {
                app.modal = Modal::RunsPicker { selected: 0 };
                return false;
            }
            KeyCode::Char('s') if !app.view.help_visible() => {
                match runtime.block_on(http.list_schedules(None)) {
                    Ok(reply) => {
                        app.set_schedules(reply.schedules);
                        app.notice = None;
                    }
                    Err(error) => {
                        app.notice = Some(format!("Schedule refresh failed: {error}"));
                    }
                }
                app.modal = Modal::Schedules {
                    selected: 0,
                    confirm_delete: None,
                };
                return false;
            }
            KeyCode::Char('n') if !app.view.help_visible() => {
                app.modal =
                    Modal::NewRun(NewRunForm::from_schema(&app.schema, &app.configured_ports));
                return false;
            }
            KeyCode::Char('R') if !app.view.help_visible() => {
                match runtime.block_on(http.reload()) {
                    Ok(reply) => {
                        app.notice = Some(
                            reply
                                .warning
                                .unwrap_or_else(|| "Reloaded workflow on server".into()),
                        );
                    }
                    Err(error) => app.notice = Some(format!("Reload failed: {error}")),
                }
                return false;
            }
            KeyCode::Char('x') if !app.view.help_visible() => {
                if let Some(run_id) = app.active_run_id.as_deref() {
                    match runtime.block_on(http.cancel_run(run_id)) {
                        Ok(_) => app.notice = Some("Cancellation requested".into()),
                        Err(error) => app.notice = Some(format!("Cancel failed: {error}")),
                    }
                }
                return false;
            }
            _ => {}
        }
    }

    let reader = app
        .observation
        .as_ref()
        .map_or(&app.detached_reader, |o| &o.reader);
    app.view.handle_key(key.code, reader);
    false
}

fn handle_interrupt(
    app: &RemoteWorkflowApp,
    runtime: &tokio::runtime::Runtime,
    http: &HttpClient,
) -> bool {
    if app.mode == AttachMode::LocalEmbedded {
        if let Some(run_id) = app.active_run_id.as_deref() {
            let _ = runtime.block_on(http.cancel_run(run_id));
        }
        app.active_run().is_some_and(|r| r.state.is_terminal())
            || app
                .observation
                .as_ref()
                .is_some_and(|o| o.status().is_some())
    } else {
        true
    }
}

fn handle_terminal_event<B: ratatui::backend::Backend>(
    app: &mut RemoteWorkflowApp,
    event: Event,
    terminal: &mut Terminal<B>,
    runtime: &tokio::runtime::Runtime,
    http: &HttpClient,
    ws: &WsClientHandle,
) -> Result<bool, B::Error> {
    match event {
        Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
            if app.mode == AttachMode::LocalEmbedded {
                if app.view.handle_copy_key(&key) {
                    return Ok(false);
                }
            } else if app.selection.has_selection() {
                let copy_combo = key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('y') | KeyCode::Char('c'));
                let plain_y = !matches!(app.modal, Modal::NewRun(_))
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && key.code == KeyCode::Char('y');
                if copy_combo || plain_y {
                    if let Some(notice) = app.selection.copy_to(app.clipboard.as_mut()) {
                        app.notice = Some(notice);
                    }
                    return Ok(false);
                }
                if key.code == KeyCode::Esc {
                    app.selection.clear();
                    return Ok(false);
                }
            }
            if handle_key(app, key, runtime, http, ws) {
                return Ok(true);
            }
        }
        Event::Mouse(mouse) => {
            if app.mode == AttachMode::LocalEmbedded {
                if matches!(app.modal, Modal::None) {
                    app.view.handle_mouse(mouse);
                }
            } else {
                match app.selection.handle_mouse(mouse) {
                    SelectionMouseOutcome::CopyRequested => {
                        if let Some(notice) = app.selection.copy_to(app.clipboard.as_mut()) {
                            app.notice = Some(notice);
                        }
                    }
                    SelectionMouseOutcome::Updated => {}
                    SelectionMouseOutcome::Started | SelectionMouseOutcome::Pass => {
                        if matches!(app.modal, Modal::None) {
                            app.view.handle_mouse_without_selection(mouse);
                        }
                    }
                }
            }
        }
        Event::Resize(w, h) => {
            terminal.resize(Rect::new(0, 0, w, h))?;
        }
        _ => {}
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::RemoteEndpoint;
    use crossterm::event::{MouseEvent, MouseEventKind};
    use http_body_util::{BodyExt, Full};
    use hyper::{
        Request, Response, StatusCode,
        body::{Bytes, Incoming},
        header::CONTENT_TYPE,
        server::conn::http1,
        service::service_fn,
    };
    use hyper_util::rt::TokioIo;
    use mf_protocol::{
        BinaryObservationFrame, ErrorCode, ErrorReply, ObservationRunInfo, PROTOCOL_VERSION,
        ReloadDisposition, ReloadReply, ServerMode,
        workflow::{RunState, StartRunReply, WorkflowServerInfo},
    };
    use mf_runtime::{InputBinding, ValueType, WorkflowInput};
    use ratatui::backend::TestBackend;
    use std::{
        convert::Infallible,
        sync::{
            Arc,
            atomic::{AtomicU8, Ordering as AtomicOrdering},
        },
    };

    fn workflow_description_json(node_id: &str) -> serde_json::Value {
        serde_json::json!({
            "version": "2026-09-29",
            "workflow_id": format!("sha256:{}", "c".repeat(64)),
            "nodes": [{"id": node_id, "kind": "fixture.task"}],
            "data_edges": [],
            "control_edges": [],
            "execution_order": [node_id]
        })
    }

    fn sample_schema() -> (WorkflowInputSchema, Vec<ConfiguredPort>) {
        let mut ports = BTreeMap::new();
        ports.insert(
            "text".into(),
            WorkflowInput {
                value_type: ValueType::String,
                required: true,
                binding: InputBinding::default(),
            },
        );
        ports.insert(
            "count".into(),
            WorkflowInput {
                value_type: ValueType::Int64,
                required: false,
                binding: InputBinding::default(),
            },
        );
        ports.insert(
            "token".into(),
            WorkflowInput {
                value_type: ValueType::String,
                required: true,
                binding: InputBinding {
                    secret: true,
                    ..InputBinding::default()
                },
            },
        );
        ports.insert(
            "opt_str".into(),
            WorkflowInput {
                value_type: ValueType::Nullable(Box::new(ValueType::String)),
                required: false,
                binding: InputBinding {
                    default: Some(serde_json::json!("short")),
                    ..InputBinding::default()
                },
            },
        );
        ports.insert(
            "long_def".into(),
            WorkflowInput {
                value_type: ValueType::String,
                required: false,
                binding: InputBinding {
                    default: Some(serde_json::json!(
                        "this default hint is much longer than twenty four chars"
                    )),
                    ..InputBinding::default()
                },
            },
        );
        ports.insert(
            "plain_num".into(),
            WorkflowInput {
                value_type: ValueType::Int64,
                required: false,
                binding: InputBinding::default(),
            },
        );
        let mut inputs = BTreeMap::new();
        inputs.insert("entry".into(), ports);
        let schema = WorkflowInputSchema {
            inputs,
            stdin: BTreeMap::new(),
        };
        let configured = vec![
            ConfiguredPort {
                name: "entry.text".into(),
                secret: false,
                value: Some(serde_json::json!("hello")),
            },
            ConfiguredPort {
                name: "entry.count".into(),
                secret: false,
                value: Some(serde_json::json!(42)),
            },
            ConfiguredPort {
                name: "entry.token".into(),
                secret: true,
                value: None,
            },
        ];
        (schema, configured)
    }

    fn sample_server(node_id: &str) -> ServerInfo {
        let (schema, configured_ports) = sample_schema();
        ServerInfo {
            protocol_version: PROTOCOL_VERSION,
            mode: ServerMode::Workflow,
            workflow_name: "demo-flow".into(),
            workflow_id: format!("sha256:{}", "c".repeat(64)),
            description: workflow_description_json(node_id),
            workflow: Some(WorkflowServerInfo {
                input_schema: serde_json::to_value(&schema).unwrap(),
                configured_ports,
                max_concurrent_runs: 4,
                streaming: false,
                autostart: false,
                restart_policy: mf_protocol::workflow::RestartPolicy::Never,
            }),
            chat: None,
            flows: None,
        }
    }

    fn sample_run(id: &str, state: RunState) -> RunSummary {
        RunSummary {
            run_id: id.into(),
            flow: None,
            workflow_id: format!("sha256:{}", "c".repeat(64)),
            state,
            created_at_ms: 1,
            finished_at_ms: state.is_terminal().then_some(50),
            elapsed_ms: 49,
            exit_code: (state == RunState::Succeeded).then_some(0),
            signal: (state == RunState::Cancelled).then_some(9),
            inputs: vec![],
            error: None,
            capture_error: None,
        }
    }

    fn buffer_text(buffer: &ratatui::buffer::Buffer) -> String {
        let area = buffer.area;
        (area.top()..area.bottom())
            .map(|y| {
                (area.left()..area.right())
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn key_press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn spawn_mock_api(
        runtime: &tokio::runtime::Runtime,
        mode: Arc<AtomicU8>,
    ) -> (RemoteEndpoint, tokio::task::JoinHandle<()>) {
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let task = runtime.spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let mode = Arc::clone(&mode);
                tokio::spawn(async move {
                    let _ = http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |req: Request<Incoming>| {
                                let mode = Arc::clone(&mode);
                                async move {
                                    let path = req.uri().path().to_owned();
                                    let _ = req.into_body().collect().await;
                                    let state = mode.load(AtomicOrdering::SeqCst);
                                    let (status, body) = if state == 2 {
                                        (
                                            StatusCode::BAD_REQUEST,
                                            serde_json::to_vec(&ErrorReply {
                                                code: ErrorCode::BadRequest,
                                                message: "mock failure".into(),
                                            })
                                            .unwrap(),
                                        )
                                    } else if path == "/api/v1/runs" {
                                        (
                                            StatusCode::OK,
                                            serde_json::to_vec(&StartRunReply {
                                                run: sample_run(
                                                    "run-created-1234",
                                                    RunState::Running,
                                                ),
                                            })
                                            .unwrap(),
                                        )
                                    } else if path == "/api/v1/reload" {
                                        let warning =
                                            (state == 1).then(|| "reload warning".to_owned());
                                        (
                                            StatusCode::OK,
                                            serde_json::to_vec(&ReloadReply {
                                                disposition: ReloadDisposition::Completed,
                                                server: None,
                                                warning,
                                            })
                                            .unwrap(),
                                        )
                                    } else if path.ends_with("/cancel") {
                                        (
                                            StatusCode::OK,
                                            serde_json::to_vec(&sample_run(
                                                "run-1",
                                                RunState::Cancelled,
                                            ))
                                            .unwrap(),
                                        )
                                    } else {
                                        (StatusCode::NOT_FOUND, b"{}".to_vec())
                                    };
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(status)
                                            .header(CONTENT_TYPE, "application/json")
                                            .body(Full::new(Bytes::from(body)))
                                            .unwrap(),
                                    )
                                }
                            }),
                        )
                        .await;
                });
            }
        });
        let endpoint = RemoteEndpoint::parse(&format!("http://{addr}")).unwrap();
        (endpoint, task)
    }

    #[test]
    fn new_run_form_from_schema_and_build_request_cover_all_types_and_errors() {
        assert_eq!(format_input_value(&serde_json::json!("raw")), "raw");
        assert_eq!(format_input_value(&serde_json::json!(123)), "123");

        let (schema, configured) = sample_schema();
        let mut form = NewRunForm::from_schema(&schema, &configured);
        assert_eq!(form.fields.len(), 6);
        assert_eq!(form.selected, 0);
        assert!(form.error.is_none());

        // Configured defaults prefill String and non-String values; empty fields are omitted.
        let req = form.build_request().unwrap();
        assert_eq!(
            req.inputs.get("entry.text"),
            Some(&serde_json::json!("hello"))
        );
        assert_eq!(req.inputs.get("entry.count"), Some(&serde_json::json!(42)));
        assert!(!req.inputs.contains_key("entry.token"));

        // Nullable(String) parses valid JSON (e.g. `null`) and falls back to raw String.
        let opt_idx = form
            .fields
            .iter()
            .position(|f| f.name == "entry.opt_str")
            .unwrap();
        form.fields[opt_idx].value = "null".into();
        let req = form.build_request().unwrap();
        assert_eq!(
            req.inputs.get("entry.opt_str"),
            Some(&serde_json::Value::Null)
        );

        form.fields[opt_idx].value = "plain text".into();
        let req = form.build_request().unwrap();
        assert_eq!(
            req.inputs.get("entry.opt_str"),
            Some(&serde_json::json!("plain text"))
        );

        // Non-string field rejects invalid JSON.
        let num_idx = form
            .fields
            .iter()
            .position(|f| f.name == "entry.plain_num")
            .unwrap();
        form.fields[num_idx].value = "not-a-number".into();
        let err = form.build_request().unwrap_err();
        assert!(err.contains("invalid JSON for `entry.plain_num`"), "{err}");
    }

    #[test]
    fn remote_workflow_app_new_and_event_handling_cover_all_message_variants() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_addr = dead.local_addr().unwrap();
        drop(dead);
        let endpoint = RemoteEndpoint::parse(&format!("http://{dead_addr}")).unwrap();
        let ws = WsClientHandle::spawn(runtime.handle(), endpoint, None);

        // Invalid workflow description and invalid input schema both yield Metadata errors.
        let mut bad_desc = sample_server("step");
        bad_desc.description = serde_json::json!({"invalid": true});
        assert!(matches!(
            RemoteWorkflowApp::new(
                AttachMode::RemoteAttach,
                "local".into(),
                bad_desc,
                None,
                true,
            ),
            Err(RemoteWorkflowError::Metadata { .. })
        ));

        let mut bad_schema = sample_server("step");
        bad_schema.workflow.as_mut().unwrap().input_schema = serde_json::json!("bad");
        assert!(matches!(
            RemoteWorkflowApp::new(
                AttachMode::RemoteAttach,
                "local".into(),
                bad_schema,
                None,
                true,
            ),
            Err(RemoteWorkflowError::Metadata { .. })
        ));

        // Non-observing app does not subscribe when selecting a run.
        let mut non_obs = RemoteWorkflowApp::new(
            AttachMode::RemoteAttach,
            "local".into(),
            sample_server("step"),
            None,
            false,
        )
        .unwrap();
        non_obs.select_run("run-quiet".into(), &ws);
        assert_eq!(non_obs.active_run_id.as_deref(), Some("run-quiet"));
        assert!(non_obs.subscribed_run_id.is_none());

        // Observing app covers every RemoteEvent and WsServerMessage branch.
        let mut app = RemoteWorkflowApp::new(
            AttachMode::RemoteAttach,
            "127.0.0.1:8787".into(),
            sample_server("step"),
            None,
            true,
        )
        .unwrap();

        app.handle_remote_event(RemoteEvent::Connection(ConnectionState::Connected), &ws);
        assert_eq!(app.connection, ConnectionState::Connected);

        // RunsSnapshot with only terminal runs picks the first.
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::RunsSnapshot {
                runs: vec![sample_run("run-done", RunState::Succeeded)],
            })),
            &ws,
        );
        assert_eq!(app.active_run_id.as_deref(), Some("run-done"));

        // RunsSnapshot with a non-terminal run prefers it when active_run_id is None.
        app.active_run_id = None;
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::RunsSnapshot {
                runs: vec![
                    sample_run("run-done", RunState::Succeeded),
                    sample_run("run-live", RunState::Running),
                ],
            })),
            &ws,
        );
        assert_eq!(app.active_run_id.as_deref(), Some("run-live"));

        // RunsSnapshot resubscribes if active_run_id is set but subscribed_run_id differs.
        app.subscribed_run_id = None;
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::RunsSnapshot {
                runs: vec![sample_run("run-live", RunState::Running)],
            })),
            &ws,
        );
        assert_eq!(app.subscribed_run_id.as_deref(), Some("run-live"));

        // RunEvent::Created auto-selects when active_run_id is None; Updated/Finished/Output handled.
        app.active_run_id = None;
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::RunEvent {
                event: RunEvent::Created {
                    run: sample_run("run-new", RunState::Running),
                },
            })),
            &ws,
        );
        assert_eq!(app.active_run_id.as_deref(), Some("run-new"));

        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::RunEvent {
                event: RunEvent::Updated {
                    run: sample_run("run-new", RunState::Running),
                },
            })),
            &ws,
        );
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::RunEvent {
                event: RunEvent::Output {
                    run_id: "run-new".into(),
                    stream: ObservationStream::Stdout,
                    text: "ignored".into(),
                },
            })),
            &ws,
        );

        // Switching run unsubscribes old run and subscribes new one.
        app.select_run("run-active".into(), &ws);
        assert_eq!(app.active_run_id.as_deref(), Some("run-active"));

        // ObservationStarted with updated WorkflowDescription rebuilds view and creates observation.
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::ObservationStarted {
                target: ObservationTarget::Run {
                    run_id: "run-active".into(),
                },
                run: ObservationRunInfo {
                    run_id: RunId::new().to_string(),
                    workflow_id: format!("sha256:{}", "c".repeat(64)),
                    started_at_ms: 1,
                    finished_at_ms: None,
                    exit_code: None,
                    signal: None,
                    elapsed_ms: 25,
                    truncated: false,
                    last_obs_seq: 0,
                },
                description: Some(workflow_description_json("updated_step")),
            })),
            &ws,
        );
        assert!(app.observation.is_some());
        assert_eq!(app.description.nodes[0].id, "updated_step");

        // Binary ObservationFrame for Logs and Traces.
        for kind in [ObservationFrameKind::Logs, ObservationFrameKind::Traces] {
            app.handle_remote_event(
                RemoteEvent::ObservationFrame(BinaryObservationFrame {
                    kind,
                    target: ObservationTarget::Run {
                        run_id: "run-active".into(),
                    },
                    run_id: "run-active".into(),
                    obs_seq: 1,
                    payload: vec![],
                }),
                &ws,
            );
        }

        // ObservationOutput for Stderr (stored) and Stdout (ignored).
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::ObservationOutput {
                target: ObservationTarget::Run {
                    run_id: "run-active".into(),
                },
                run_id: "run-active".into(),
                stream: ObservationStream::Stderr,
                text: "stderr line\n".into(),
            })),
            &ws,
        );
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::ObservationOutput {
                target: ObservationTarget::Run {
                    run_id: "run-active".into(),
                },
                run_id: "run-active".into(),
                stream: ObservationStream::Stdout,
                text: "stdout line\n".into(),
            })),
            &ws,
        );
        assert!(
            app.observation
                .as_ref()
                .unwrap()
                .capture_view()
                .stderr_tail
                .contains("stderr line")
        );

        // ObservationFinished sets capture_error and marks completion status.
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::ObservationFinished {
                target: ObservationTarget::Run {
                    run_id: "run-active".into(),
                },
                run_id: "run-active".into(),
                exit_code: Some(1),
                signal: None,
                elapsed_ms: 100,
                capture_error: Some("capture truncated".into()),
            })),
            &ws,
        );
        assert!(app.observation.as_ref().unwrap().status().is_some());
        assert_eq!(
            app.observation
                .as_ref()
                .unwrap()
                .capture_view()
                .error
                .as_deref(),
            Some("capture truncated")
        );

        // RunEvent::Finished updates run state.
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::RunEvent {
                event: RunEvent::Finished {
                    run: sample_run("run-new", RunState::Succeeded),
                },
            })),
            &ws,
        );

        // GlobalEvent::WorkflowReloaded with warning and without warning.
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::GlobalEvent {
                event: GlobalEvent::WorkflowReloaded {
                    flow: None,
                    server: Box::new(sample_server("reloaded_step")),
                    warning: Some("reloaded with warning".into()),
                },
            })),
            &ws,
        );
        assert_eq!(app.description.nodes[0].id, "reloaded_step");
        assert_eq!(app.notice.as_deref(), Some("reloaded with warning"));

        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::GlobalEvent {
                event: GlobalEvent::WorkflowReloaded {
                    flow: None,
                    server: Box::new(sample_server("reloaded_step")),
                    warning: None,
                },
            })),
            &ws,
        );
        assert_eq!(app.notice.as_deref(), Some("Workflow reloaded on server"));

        // WsServerMessage::Error sets notice; unrelated messages are ignored.
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::Error(ErrorReply {
                code: ErrorCode::Busy,
                message: "server busy".into(),
            }))),
            &ws,
        );
        assert_eq!(app.notice.as_deref(), Some("server busy"));

        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::Pong { nonce: 1 })),
            &ws,
        );
        drop(ws);
    }

    #[test]
    fn remote_workflow_app_draw_covers_local_embedded_remote_status_bar_and_modals() {
        let mut terminal = Terminal::new(TestBackend::new(140, 36)).unwrap();

        // 1. LocalEmbedded draws the full-screen ObservationView directly.
        let mut local = RemoteWorkflowApp::new(
            AttachMode::LocalEmbedded,
            "unix:/tmp/local.sock".into(),
            sample_server("step"),
            None,
            true,
        )
        .unwrap();
        local.draw(&mut terminal).unwrap();
        let local_screen = buffer_text(terminal.backend().buffer());
        assert!(local_screen.contains("Workflow:"), "{local_screen}");

        // 2. RemoteAttach covers all connection states, standby vs active run, notice vs legend.
        let mut app = RemoteWorkflowApp::new(
            AttachMode::RemoteAttach,
            "127.0.0.1:8787".into(),
            sample_server("step"),
            None,
            true,
        )
        .unwrap();

        for (conn, expected) in [
            (ConnectionState::Connecting, "Connecting..."),
            (ConnectionState::Connected, "Connected"),
            (
                ConnectionState::Reconnecting {
                    attempt: 3,
                    detail: "retry".into(),
                },
                "Reconnecting (#3)...",
            ),
            (
                ConnectionState::Disconnected {
                    detail: "closed".into(),
                },
                "Disconnected: closed",
            ),
        ] {
            app.connection = conn;
            app.draw(&mut terminal).unwrap();
            let screen = buffer_text(terminal.backend().buffer());
            assert!(screen.contains(expected), "{screen}");
            assert!(screen.contains("standby"), "{screen}");
            assert!(screen.contains("[r]Runs"), "{screen}");
        }

        // Active run + live observation + notice banner.
        let active = sample_run("run-1234567890", RunState::Succeeded);
        app.runs = vec![
            active.clone(),
            sample_run("run-cancelled-1", RunState::Cancelled),
            sample_run("run-running-1", RunState::Running),
        ];
        app.active_run_id = Some(active.run_id.clone());
        let reader = ObservationReader::detached(app.description.clone(), RunId::new()).unwrap();
        app.observation = Some(LocalObservation::remote(reader, Duration::from_millis(50)));
        app.notice = Some("Custom status notice".into());
        app.draw(&mut terminal).unwrap();
        let live_screen = buffer_text(terminal.backend().buffer());
        assert!(live_screen.contains("run:run-1234"), "{live_screen}");
        assert!(
            live_screen.contains("Custom status notice"),
            "{live_screen}"
        );

        // 3. RunsPicker modal: empty and populated (exit code, signal, running '-').
        app.modal = Modal::RunsPicker { selected: 0 };
        app.draw(&mut terminal).unwrap();
        let picker_screen = buffer_text(terminal.backend().buffer());
        assert!(picker_screen.contains("exit 0"), "{picker_screen}");
        assert!(picker_screen.contains("sig 9"), "{picker_screen}");

        app.runs.clear();
        app.active_run_id = None;
        app.draw(&mut terminal).unwrap();
        let empty_picker = buffer_text(terminal.backend().buffer());
        assert!(empty_picker.contains("No runs yet"), "{empty_picker}");

        // 4. NewRun modal: empty schema, then rich schema (secret, server default, short/long default, error).
        app.modal = Modal::NewRun(NewRunForm::default());
        app.draw(&mut terminal).unwrap();
        let empty_form = buffer_text(terminal.backend().buffer());
        assert!(empty_form.contains("no startup inputs"), "{empty_form}");

        let (schema, configured) = sample_schema();
        let mut form = NewRunForm::from_schema(&schema, &configured);
        let token_idx = form
            .fields
            .iter()
            .position(|f| f.name == "entry.token")
            .unwrap();
        form.fields[token_idx].value = "secret-val".into();
        form.error = Some("invalid input".into());
        app.modal = Modal::NewRun(form);
        app.draw(&mut terminal).unwrap();
        let form_screen = buffer_text(terminal.backend().buffer());
        assert!(
            form_screen.contains("[secret configured on server]"),
            "{form_screen}"
        );
        assert!(form_screen.contains("[server default]"), "{form_screen}");
        assert!(form_screen.contains("[has default]"), "{form_screen}");
        assert!(form_screen.contains("••••••••••"), "{form_screen}");
        assert!(form_screen.contains("(\"short\")"), "{form_screen}");
        assert!(
            form_screen.contains("Error: invalid input"),
            "{form_screen}"
        );
    }

    #[test]
    fn handle_key_interrupt_and_terminal_events_cover_all_modals_and_modes() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let api_mode = Arc::new(AtomicU8::new(0));
        let (endpoint, server_task) = spawn_mock_api(&runtime, Arc::clone(&api_mode));
        let http = HttpClient::new(endpoint.clone(), None).unwrap();
        let ws = WsClientHandle::spawn(runtime.handle(), endpoint, None);

        let mut app = RemoteWorkflowApp::new(
            AttachMode::RemoteAttach,
            "127.0.0.1:8787".into(),
            sample_server("step"),
            None,
            true,
        )
        .unwrap();

        // Open RunsPicker via 'r' on empty runs, navigate, open NewRun via 'n', Esc back.
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Char('r')),
            &runtime,
            &http,
            &ws
        ));
        assert!(matches!(app.modal, Modal::RunsPicker { selected: 0 }));
        handle_key(&mut app, key_press(KeyCode::Down), &runtime, &http, &ws);
        handle_key(&mut app, key_press(KeyCode::Enter), &runtime, &http, &ws);
        handle_key(
            &mut app,
            key_press(KeyCode::Char('z')),
            &runtime,
            &http,
            &ws,
        );
        handle_key(
            &mut app,
            key_press(KeyCode::Char('n')),
            &runtime,
            &http,
            &ws,
        );
        assert!(matches!(app.modal, Modal::NewRun(_)));
        handle_key(&mut app, key_press(KeyCode::Esc), &runtime, &http, &ws);
        assert!(matches!(app.modal, Modal::None));

        // Populated RunsPicker navigation, Enter selection, and 'r' close.
        app.runs = vec![
            sample_run("run-a", RunState::Running),
            sample_run("run-b", RunState::Succeeded),
        ];
        handle_key(
            &mut app,
            key_press(KeyCode::Char('r')),
            &runtime,
            &http,
            &ws,
        );
        handle_key(
            &mut app,
            key_press(KeyCode::Char('j')),
            &runtime,
            &http,
            &ws,
        );
        assert!(matches!(app.modal, Modal::RunsPicker { selected: 1 }));
        handle_key(
            &mut app,
            key_press(KeyCode::Char('k')),
            &runtime,
            &http,
            &ws,
        );
        assert!(matches!(app.modal, Modal::RunsPicker { selected: 0 }));
        handle_key(&mut app, key_press(KeyCode::Down), &runtime, &http, &ws);
        handle_key(&mut app, key_press(KeyCode::Enter), &runtime, &http, &ws);
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.active_run_id.as_deref(), Some("run-b"));

        handle_key(
            &mut app,
            key_press(KeyCode::Char('r')),
            &runtime,
            &http,
            &ws,
        );
        handle_key(
            &mut app,
            key_press(KeyCode::Char('r')),
            &runtime,
            &http,
            &ws,
        );
        assert!(matches!(app.modal, Modal::None));

        // NewRun modal: typing, backspace, Tab/BackTab, invalid JSON error, HTTP error, HTTP success.
        handle_key(
            &mut app,
            key_press(KeyCode::Char('n')),
            &runtime,
            &http,
            &ws,
        );
        assert!(matches!(app.modal, Modal::NewRun(_)));
        handle_key(&mut app, key_press(KeyCode::Tab), &runtime, &http, &ws);
        handle_key(&mut app, key_press(KeyCode::BackTab), &runtime, &http, &ws);
        handle_key(&mut app, key_press(KeyCode::Home), &runtime, &http, &ws);
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            &runtime,
            &http,
            &ws,
        );
        // Navigate to `entry.plain_num` (Int64) and type invalid JSON.
        if let Modal::NewRun(form) = &mut app.modal {
            form.selected = form
                .fields
                .iter()
                .position(|f| f.name == "entry.plain_num")
                .unwrap();
        }
        handle_key(
            &mut app,
            key_press(KeyCode::Char('b')),
            &runtime,
            &http,
            &ws,
        );
        handle_key(&mut app, key_press(KeyCode::Enter), &runtime, &http, &ws);
        assert!(matches!(
            &app.modal,
            Modal::NewRun(form) if form.error.as_deref().is_some_and(|e| e.contains("invalid JSON"))
        ));
        handle_key(
            &mut app,
            key_press(KeyCode::Backspace),
            &runtime,
            &http,
            &ws,
        );

        // Valid request with failing HTTP server sets form.error.
        api_mode.store(2, AtomicOrdering::SeqCst);
        handle_key(&mut app, key_press(KeyCode::Enter), &runtime, &http, &ws);
        assert!(matches!(
            &app.modal,
            Modal::NewRun(form) if form.error.is_some()
        ));

        // Valid request with succeeding HTTP server upserts run, closes modal, selects run.
        api_mode.store(0, AtomicOrdering::SeqCst);
        handle_key(&mut app, key_press(KeyCode::Enter), &runtime, &http, &ws);
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.active_run_id.as_deref(), Some("run-created-1234"));

        // RemoteAttach top-level actions: 'R' (ok, warning, err), 'x' (ok, err, none), Tab, 'q', Ctrl-C.
        handle_key(
            &mut app,
            key_press(KeyCode::Char('R')),
            &runtime,
            &http,
            &ws,
        );
        assert_eq!(app.notice.as_deref(), Some("Reloaded workflow on server"));
        api_mode.store(1, AtomicOrdering::SeqCst);
        handle_key(
            &mut app,
            key_press(KeyCode::Char('R')),
            &runtime,
            &http,
            &ws,
        );
        assert_eq!(app.notice.as_deref(), Some("reload warning"));
        api_mode.store(2, AtomicOrdering::SeqCst);
        handle_key(
            &mut app,
            key_press(KeyCode::Char('R')),
            &runtime,
            &http,
            &ws,
        );
        assert!(
            app.notice
                .as_deref()
                .is_some_and(|n| n.starts_with("Reload failed:"))
        );

        api_mode.store(0, AtomicOrdering::SeqCst);
        handle_key(
            &mut app,
            key_press(KeyCode::Char('x')),
            &runtime,
            &http,
            &ws,
        );
        assert_eq!(app.notice.as_deref(), Some("Cancellation requested"));
        api_mode.store(2, AtomicOrdering::SeqCst);
        handle_key(
            &mut app,
            key_press(KeyCode::Char('x')),
            &runtime,
            &http,
            &ws,
        );
        assert!(
            app.notice
                .as_deref()
                .is_some_and(|n| n.starts_with("Cancel failed:"))
        );

        app.active_run_id = None;
        app.notice = None;
        handle_key(
            &mut app,
            key_press(KeyCode::Char('x')),
            &runtime,
            &http,
            &ws,
        );
        assert!(app.notice.is_none());

        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Tab),
            &runtime,
            &http,
            &ws
        ));
        assert!(handle_key(
            &mut app,
            key_press(KeyCode::Char('q')),
            &runtime,
            &http,
            &ws
        ));
        assert!(handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &runtime,
            &http,
            &ws,
        ));
        assert!(handle_interrupt(&app, &runtime, &http));

        // LocalEmbedded mode: Ctrl-C cancels running run; finished run exits on Ctrl-C, q, Enter, Esc.
        api_mode.store(0, AtomicOrdering::SeqCst);
        let mut local = RemoteWorkflowApp::new(
            AttachMode::LocalEmbedded,
            "local".into(),
            sample_server("step"),
            Some("run-live".into()),
            true,
        )
        .unwrap();
        local.runs = vec![sample_run("run-live", RunState::Running)];
        assert!(!handle_key(
            &mut local,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &runtime,
            &http,
            &ws,
        ));
        assert!(!handle_key(
            &mut local,
            key_press(KeyCode::Char('q')),
            &runtime,
            &http,
            &ws
        ));
        assert!(!handle_interrupt(&local, &runtime, &http));

        local.runs[0].state = RunState::Succeeded;
        assert!(handle_key(
            &mut local,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &runtime,
            &http,
            &ws,
        ));
        assert!(handle_key(
            &mut local,
            key_press(KeyCode::Char('q')),
            &runtime,
            &http,
            &ws
        ));
        assert!(handle_key(
            &mut local,
            key_press(KeyCode::Enter),
            &runtime,
            &http,
            &ws
        ));
        assert!(handle_key(
            &mut local,
            key_press(KeyCode::Esc),
            &runtime,
            &http,
            &ws
        ));
        assert!(handle_interrupt(&local, &runtime, &http));

        // handle_terminal_event covers Key (press/release), Mouse (modal open/closed), Resize, other.
        let mut terminal = Terminal::with_options(
            TestBackend::new(100, 30),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 100, 30)),
            },
        )
        .unwrap();
        let mouse = Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 4,
            row: 6,
            modifiers: KeyModifiers::NONE,
        });
        assert!(
            !handle_terminal_event(&mut app, mouse.clone(), &mut terminal, &runtime, &http, &ws)
                .unwrap()
        );
        app.modal = Modal::RunsPicker { selected: 0 };
        assert!(
            !handle_terminal_event(&mut app, mouse, &mut terminal, &runtime, &http, &ws).unwrap()
        );
        app.modal = Modal::None;
        assert!(
            !handle_terminal_event(
                &mut app,
                Event::Resize(80, 20),
                &mut terminal,
                &runtime,
                &http,
                &ws,
            )
            .unwrap()
        );
        assert_eq!(terminal.current_buffer_mut().area, Rect::new(0, 0, 80, 20));
        assert!(
            !handle_terminal_event(
                &mut app,
                Event::FocusGained,
                &mut terminal,
                &runtime,
                &http,
                &ws,
            )
            .unwrap()
        );
        assert!(
            !handle_terminal_event(
                &mut app,
                Event::Key(key_press(KeyCode::Tab)),
                &mut terminal,
                &runtime,
                &http,
                &ws,
            )
            .unwrap()
        );
        let mut release_q = key_press(KeyCode::Char('q'));
        release_q.kind = KeyEventKind::Release;
        assert!(
            !handle_terminal_event(
                &mut app,
                Event::Key(release_q),
                &mut terminal,
                &runtime,
                &http,
                &ws,
            )
            .unwrap()
        );
        assert!(
            handle_terminal_event(
                &mut app,
                Event::Key(key_press(KeyCode::Char('q'))),
                &mut terminal,
                &runtime,
                &http,
                &ws,
            )
            .unwrap()
        );

        drop(ws);
        server_task.abort();
    }

    #[test]
    fn run_remote_workflow_requires_terminal_or_valid_metadata() {
        let mut server = sample_server("step");
        server.description = serde_json::json!({});
        let config = RemoteConfig {
            endpoint: RemoteEndpoint::parse("http://127.0.0.1:1").unwrap(),
            token: None,
            observe: true,
        };
        let err = run_remote_workflow(config, server, AttachMode::RemoteAttach, None).unwrap_err();
        assert!(matches!(
            err,
            RemoteWorkflowError::TerminalRequired | RemoteWorkflowError::Metadata { .. }
        ));
    }

    #[test]
    fn flow_scoped_workflow_app_filters_events_and_switches_flows() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let endpoint = RemoteEndpoint::parse("http://127.0.0.1:1").unwrap();
        let http = HttpClient::new(endpoint.clone(), None)
            .unwrap()
            .with_flow("alpha");
        let ws = WsClientHandle::spawn(runtime.handle(), endpoint, None);

        let mut app = RemoteWorkflowApp::new_with_flow(
            AttachMode::RemoteAttach,
            "127.0.0.1:8787".into(),
            sample_server("step_a"),
            None,
            true,
            Some("alpha".into()),
        )
        .unwrap();

        let mk_run = |id: &str, flow: &str| RunSummary {
            run_id: id.into(),
            flow: Some(flow.into()),
            workflow_id: "wf-a".into(),
            state: RunState::Running,
            created_at_ms: 1,
            finished_at_ms: None,
            elapsed_ms: 10,
            exit_code: None,
            signal: None,
            inputs: vec![],
            error: None,
            capture_error: None,
        };

        // RunsSnapshot and RunEvent filter out foreign flows.
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::RunsSnapshot {
                runs: vec![mk_run("r-other", "beta"), mk_run("r-own", "alpha")],
            })),
            &ws,
        );
        assert_eq!(app.runs.len(), 1);
        assert_eq!(app.runs[0].run_id, "r-own");

        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::RunEvent {
                event: RunEvent::Created {
                    run: mk_run("r-foreign-new", "beta"),
                },
            })),
            &ws,
        );
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::RunEvent {
                event: RunEvent::Updated {
                    run: mk_run("r-foreign-upd", "beta"),
                },
            })),
            &ws,
        );
        assert_eq!(app.runs.len(), 1);

        // Foreign FlowReloaded and WorkflowReloaded are ignored; own FlowReloaded applies.
        let mk_flow = |name: &str, node: &str| FlowInfo {
            name: name.into(),
            kind: mf_protocol::flows::FlowKind::Workflow,
            executable: format!("/tmp/{name}"),
            definition: None,
            workflow_id: "wf-new".into(),
            description: workflow_description_json(node),
            workflow: sample_server(node).workflow,
            chat: None,
            registered_at_ms: 2,
        };
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::GlobalEvent {
                event: GlobalEvent::FlowReloaded {
                    flow: Box::new(mk_flow("beta", "foreign_step")),
                    warning: Some("foreign".into()),
                },
            })),
            &ws,
        );
        assert_eq!(app.description.nodes[0].id, "step_a");

        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::GlobalEvent {
                event: GlobalEvent::FlowReloaded {
                    flow: Box::new(mk_flow("alpha", "reloaded_alpha")),
                    warning: None,
                },
            })),
            &ws,
        );
        assert_eq!(app.description.nodes[0].id, "reloaded_alpha");

        // Status bar shows flow:alpha and [F]Flows shortcut.
        app.notice = None;
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        app.draw(&mut terminal).unwrap();
        let row0: String = (0..120)
            .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
            .collect();
        assert!(row0.contains("flow:alpha"), "{row0}");
        assert!(row0.contains("[F]Flows"), "{row0}");

        // FlowUnregistered for own flow surfaces a notice.
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::GlobalEvent {
                event: GlobalEvent::FlowUnregistered {
                    name: "alpha".into(),
                },
            })),
            &ws,
        );
        assert!(app.notice.as_deref().unwrap().contains("unregistered"));

        // Pressing 'F' requests flow switch and exits the workflow loop.
        assert!(handle_key(
            &mut app,
            key_press(KeyCode::Char('F')),
            &runtime,
            &http,
            &ws,
        ));
        assert!(app.switch_flow);
        drop(ws);
    }

    #[test]
    fn workflow_attach_schedules_modal_lists_pauses_opens_runs_and_deletes() {
        use mf_protocol::schedules::{
            DeleteScheduleReply, ScheduleDispatchStatus, ScheduleListReply, ScheduleState,
            ScheduleTarget,
        };

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let mk_sched =
            |id: &str, flow: &str, state: ScheduleState, run_id: Option<&str>| ScheduleInfo {
                id: id.into(),
                name: Some(format!("Job {id}")),
                flow: flow.into(),
                expr: "@hourly".into(),
                timezone: Some("UTC".into()),
                enabled: state == ScheduleState::Active,
                state,
                target: ScheduleTarget::Workflow {
                    inputs: serde_json::Map::new(),
                },
                created_at_ms: 100,
                updated_at_ms: 100,
                next_window_start_ms: Some(1_900_000_000_000),
                next_window_end_ms: Some(1_900_000_000_000),
                planned_fire_at_ms: (state == ScheduleState::Active).then_some(1_900_000_000_000),
                last_fire_at_ms: run_id.map(|_| 1_899_000_000_000),
                last_run_id: run_id.map(str::to_owned),
                last_session_id: None,
                last_turn_id: None,
                last_status: run_id.map(|_| ScheduleDispatchStatus::Dispatched),
                last_error: None,
                run_count: u64::from(run_id.is_some()),
            };

        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = runtime.spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let _ = http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |req: Request<Incoming>| async move {
                                let method = req.method().as_str().to_owned();
                                let path = req.uri().path().to_owned();
                                let _ = req.into_body().collect().await;
                                let (status, body) = match (method.as_str(), path.as_str()) {
                                    ("GET", "/api/v1/flows/alpha/schedules") => (
                                        StatusCode::OK,
                                        serde_json::to_vec(&ScheduleListReply {
                                            server_time_ms: 1_000,
                                            schedules: vec![
                                                mk_sched(
                                                    "sched-1",
                                                    "alpha",
                                                    ScheduleState::Active,
                                                    Some("run-from-sched"),
                                                ),
                                                mk_sched(
                                                    "sched-2",
                                                    "alpha",
                                                    ScheduleState::Active,
                                                    None,
                                                ),
                                            ],
                                        })
                                        .unwrap(),
                                    ),
                                    ("PATCH", "/api/v1/flows/alpha/schedules/sched-1") => (
                                        StatusCode::OK,
                                        serde_json::to_vec(&mk_sched(
                                            "sched-1",
                                            "alpha",
                                            ScheduleState::Paused,
                                            Some("run-from-sched"),
                                        ))
                                        .unwrap(),
                                    ),
                                    ("DELETE", "/api/v1/flows/alpha/schedules/sched-2") => (
                                        StatusCode::OK,
                                        serde_json::to_vec(&DeleteScheduleReply {
                                            id: "sched-2".into(),
                                            removed: true,
                                        })
                                        .unwrap(),
                                    ),
                                    _ => (StatusCode::NOT_FOUND, b"{}".to_vec()),
                                };
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(status)
                                        .header(CONTENT_TYPE, "application/json")
                                        .body(Full::new(Bytes::from(body)))
                                        .unwrap(),
                                )
                            }),
                        )
                        .await;
                });
            }
        });

        let endpoint = RemoteEndpoint::parse(&format!("http://{addr}")).unwrap();
        let http = HttpClient::new(endpoint.clone(), None)
            .unwrap()
            .with_flow("alpha");
        let ws = WsClientHandle::spawn(runtime.handle(), endpoint, None);

        let mut app = RemoteWorkflowApp::new_with_flow(
            AttachMode::RemoteAttach,
            "127.0.0.1:8787".into(),
            sample_server("step_a"),
            None,
            true,
            Some("alpha".into()),
        )
        .unwrap();

        // Live schedule events filter by flow, and own flow events upsert schedules.
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::GlobalEvent {
                event: GlobalEvent::ScheduleCreated {
                    schedule: Box::new(mk_sched(
                        "sched-other",
                        "beta",
                        ScheduleState::Active,
                        None,
                    )),
                },
            })),
            &ws,
        );
        assert!(app.schedules.is_empty());
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::GlobalEvent {
                event: GlobalEvent::ScheduleCreated {
                    schedule: Box::new(mk_sched("sched-ws", "alpha", ScheduleState::Active, None)),
                },
            })),
            &ws,
        );
        assert_eq!(app.schedules.len(), 1);
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::GlobalEvent {
                event: GlobalEvent::ScheduleUpdated {
                    schedule: Box::new(mk_sched("sched-ws", "alpha", ScheduleState::Paused, None)),
                },
            })),
            &ws,
        );
        assert_eq!(app.schedules[0].state, ScheduleState::Paused);

        // Press 's' to load and open Schedules modal.
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Char('s')),
            &runtime,
            &http,
            &ws,
        ));
        assert!(matches!(app.modal, Modal::Schedules { selected: 0, .. }));
        assert_eq!(app.schedules.len(), 2);

        // Refresh ('g'), Up/Down, unknown key, and Esc close/reopen.
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Char('g')),
            &runtime,
            &http,
            &ws,
        ));
        assert_eq!(app.notice.as_deref(), Some("Refreshed schedules"));
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Down),
            &runtime,
            &http,
            &ws,
        ));
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Up),
            &runtime,
            &http,
            &ws,
        ));
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Char('z')),
            &runtime,
            &http,
            &ws,
        ));
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Esc),
            &runtime,
            &http,
            &ws,
        ));
        assert!(matches!(app.modal, Modal::None));
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Char('s')),
            &runtime,
            &http,
            &ws,
        ));

        // Render Schedules modal.
        let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
        app.draw(&mut terminal).unwrap();
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(rendered.contains("Schedules (2)"));
        assert!(rendered.contains("Job sched-1"));

        // Pause sched-1 with 'p'.
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Char('p')),
            &runtime,
            &http,
            &ws,
        ));
        assert_eq!(app.schedules[0].state, ScheduleState::Paused);

        // Move to sched-2 (no run yet -> Enter sets notice, stays in modal).
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Down),
            &runtime,
            &http,
            &ws,
        ));
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Enter),
            &runtime,
            &http,
            &ws,
        ));
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .contains("has not dispatched")
        );

        // Two-step delete sched-2.
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Char('d')),
            &runtime,
            &http,
            &ws,
        ));
        assert!(matches!(
            app.modal,
            Modal::Schedules {
                confirm_delete: Some(ref id),
                ..
            } if id == "sched-2"
        ));
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Char('d')),
            &runtime,
            &http,
            &ws,
        ));
        assert_eq!(app.schedules.len(), 1);

        // Live delete clears pending confirm_delete and clamps modal selection.
        app.modal = Modal::Schedules {
            selected: 0,
            confirm_delete: Some("sched-1".into()),
        };
        app.handle_remote_event(
            RemoteEvent::Message(Box::new(WsServerMessage::GlobalEvent {
                event: GlobalEvent::ScheduleDeleted {
                    id: "sched-1".into(),
                    flow: "alpha".into(),
                },
            })),
            &ws,
        );
        assert!(app.schedules.is_empty());
        assert!(matches!(
            app.modal,
            Modal::Schedules {
                selected: 0,
                confirm_delete: None
            }
        ));

        // Re-fetch and open sched-1's last_run_id via Enter.
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Char('g')),
            &runtime,
            &http,
            &ws,
        ));
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Enter),
            &runtime,
            &http,
            &ws,
        ));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.active_run_id.as_deref(), Some("run-from-sched"));

        // HTTP error branches for 's', 'g', 'p', and 'd' against a closed endpoint.
        let dead_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);
        let dead_http = HttpClient::new(
            RemoteEndpoint::parse(&format!("http://{dead_addr}")).unwrap(),
            None,
        )
        .unwrap();
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Char('s')),
            &runtime,
            &dead_http,
            &ws,
        ));
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .starts_with("Schedule refresh failed:")
        );
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Char('g')),
            &runtime,
            &dead_http,
            &ws,
        ));
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .starts_with("Schedule refresh failed:")
        );
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Char('p')),
            &runtime,
            &dead_http,
            &ws,
        ));
        assert!(
            app.notice
                .as_deref()
                .unwrap()
                .starts_with("Schedule update failed:")
        );
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Char('d')),
            &runtime,
            &dead_http,
            &ws,
        ));
        assert!(!handle_key(
            &mut app,
            key_press(KeyCode::Char('d')),
            &runtime,
            &dead_http,
            &ws,
        ));
        assert!(app.notice.as_deref().unwrap().starts_with("Delete failed:"));

        // Viewport selection + right-click copy works on RemoteWorkflowApp.
        let copied = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        struct Clip(std::sync::Arc<std::sync::Mutex<Vec<String>>>);
        impl Clipboard for Clip {
            fn copy(&mut self, text: &str) -> Result<(), crate::clipboard::ClipboardError> {
                self.0.lock().unwrap().push(text.to_owned());
                Ok(())
            }
        }
        app.clipboard = Box::new(Clip(std::sync::Arc::clone(&copied)));
        app.modal = Modal::None;
        let mut terminal = Terminal::with_options(
            ratatui::backend::TestBackend::new(100, 24),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 100, 24)),
            },
        )
        .unwrap();
        app.draw(&mut terminal).unwrap();
        let drag_events = [
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: 3,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(crossterm::event::MouseButton::Left),
                column: 11,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(crossterm::event::MouseButton::Left),
                column: 11,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(crossterm::event::MouseButton::Right),
                column: 6,
                row: 0,
                modifiers: KeyModifiers::NONE,
            }),
        ];
        for ev in drag_events {
            assert!(
                !handle_terminal_event(&mut app, ev, &mut terminal, &runtime, &dead_http, &ws)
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
        // Ctrl+Y, plain 'y', and Esc handle active selection in RemoteWorkflowApp.
        assert!(
            !handle_terminal_event(
                &mut app,
                Event::Key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)),
                &mut terminal,
                &runtime,
                &dead_http,
                &ws,
            )
            .unwrap()
        );
        assert_eq!(copied.lock().unwrap().len(), 2);
        assert!(
            !handle_terminal_event(
                &mut app,
                Event::Key(key_press(KeyCode::Char('y'))),
                &mut terminal,
                &runtime,
                &dead_http,
                &ws,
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
                &ws,
            )
            .unwrap()
        );
        assert!(!app.selection.has_selection());

        // LocalEmbedded mode routes mouse selection and copy keys to ObservationView.
        app.mode = AttachMode::LocalEmbedded;
        app.draw(&mut terminal).unwrap();
        for ev in [
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: 0,
                row: 22,
                modifiers: KeyModifiers::NONE,
            }),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Drag(crossterm::event::MouseButton::Left),
                column: 5,
                row: 22,
                modifiers: KeyModifiers::NONE,
            }),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Up(crossterm::event::MouseButton::Left),
                column: 5,
                row: 22,
                modifiers: KeyModifiers::NONE,
            }),
            Event::Key(key_press(KeyCode::Esc)),
        ] {
            assert!(
                !handle_terminal_event(&mut app, ev, &mut terminal, &runtime, &dead_http, &ws)
                    .unwrap()
            );
        }

        drop(ws);
        server_task.abort();
    }
}
