//! Interactive TUI for local-server and remote Workflow Service observation & run triggering.

use crate::{
    receiver::ObservationReader,
    remote::{
        AttachMode, ConnectionState, HttpClient, RemoteConfig, RemoteError, RemoteEvent,
        WsClientHandle,
    },
    run::{
        LocalObservation, ObservationView, Presentation, RunError, SignalGuard, TerminalGuard,
        terminal_area,
    },
};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use mf_protocol::{
    GlobalEvent, ObservationFrameKind, ObservationStream, ObservationTarget, ServerInfo,
    WsServerMessage,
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
        Ok(StartRunRequest { inputs })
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
    RunsPicker { selected: usize },
    NewRun(NewRunForm),
}

struct RemoteWorkflowApp {
    mode: AttachMode,
    endpoint_label: String,
    connection: ConnectionState,
    server: ServerInfo,
    description: WorkflowDescription,
    schema: WorkflowInputSchema,
    configured_ports: Vec<ConfiguredPort>,
    runs: Vec<RunSummary>,
    active_run_id: Option<String>,
    subscribed_run_id: Option<String>,
    observation: Option<LocalObservation>,
    detached_reader: ObservationReader,
    view: ObservationView,
    modal: Modal,
    notice: Option<String>,
    observe: bool,
}

impl RemoteWorkflowApp {
    fn new(
        mode: AttachMode,
        endpoint_label: String,
        server: ServerInfo,
        initial_run_id: Option<String>,
        observe: bool,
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
            connection: ConnectionState::Connecting,
            server,
            description,
            schema,
            configured_ports,
            runs: Vec::new(),
            subscribed_run_id: initial_run_id.clone().filter(|_| observe),
            active_run_id: initial_run_id,
            observation: None,
            detached_reader,
            view,
            modal: Modal::None,
            notice: None,
            observe,
        })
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
                    self.runs = runs;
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
                        let id = run.run_id.clone();
                        self.upsert_run(run);
                        if self.active_run_id.is_none() {
                            self.select_run(id, ws);
                        }
                    }
                    RunEvent::Updated { run } | RunEvent::Finished { run } => {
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
                    event: GlobalEvent::WorkflowReloaded { server, warning },
                } => {
                    if let Ok(desc) =
                        serde_json::from_value::<WorkflowDescription>(server.description.clone())
                    {
                        if let Ok(view) = ObservationView::new(&desc) {
                            self.view = view;
                        }
                        if let Ok(reader) = ObservationReader::detached(desc.clone(), RunId::new())
                        {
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
                    self.server = *server;
                    self.notice =
                        Some(warning.unwrap_or_else(|| "Workflow reloaded on server".into()));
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

    fn draw(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<Box<dyn Write>>>,
    ) -> io::Result<()> {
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
                Modal::NewRun(form) => {
                    render_new_run_modal(frame, full, form);
                }
            }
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
        let mut spans = vec![
            Span::styled(format!(" {dot} "), Style::default().fg(dot_color)),
            Span::styled(
                format!("{} ", self.endpoint_label),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(
                "[{conn_text}] · {} · {run_label}",
                self.server.workflow_name
            )),
        ];
        if let Some(notice) = &self.notice {
            spans.push(Span::styled(
                format!(" · {notice}"),
                Style::default().fg(Color::Yellow),
            ));
        } else {
            spans.push(Span::styled(
                " · [r]Runs [n]New [R]Reload [x]Cancel [q]Detach",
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
    let mut app = RemoteWorkflowApp::new(
        mode,
        config.endpoint.display_label(),
        server,
        initial_run_id,
        config.observe,
    )?;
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
            if signal.interrupted.swap(false, Ordering::Relaxed) {
                if mode == AttachMode::LocalEmbedded {
                    if let Some(run_id) = app.active_run_id.as_deref() {
                        let _ = runtime.block_on(http.cancel_run(run_id));
                    }
                    if app.active_run().is_some_and(|r| r.state.is_terminal())
                        || app
                            .observation
                            .as_ref()
                            .is_some_and(|o| o.status().is_some())
                    {
                        break;
                    }
                } else {
                    break;
                }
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
                match event {
                    Event::Key(key)
                        if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                    {
                        if handle_key(&mut app, key, &runtime, &http, &ws) {
                            should_exit = true;
                            break;
                        }
                    }
                    Event::Mouse(mouse) => {
                        if matches!(app.modal, Modal::None) {
                            app.view.handle_mouse(mouse);
                        }
                    }
                    Event::Resize(w, h) => {
                        terminal
                            .resize(Rect::new(0, 0, w, h))
                            .context(TerminalSnafu)?;
                    }
                    _ => {}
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
    Ok(0)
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
            KeyCode::Char('r') if !app.view.help_visible() => {
                app.modal = Modal::RunsPicker { selected: 0 };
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
