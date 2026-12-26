//! Supervision and terminal presentation for one locally launched workflow.

mod pips;
use mf_runtime::{
    callback::{CallbackSites, HostCallbacks},
    callback_rpc::{
        HostSession,
        host::{Listener, Server},
    },
};

use pips::{PipGrid, PipScene, PipSurface};

use crate::{
    clipboard::{Clipboard, SystemClipboard},
    duration::format_duration_ns,
    graph::{
        BodyDisplay, ConnectionView, GraphCluster, GraphError, GraphLayout, GraphRect, GraphView,
    },
    logs::LogSnapshot,
    manifest::{ManifestReadError, read_manifest},
    receiver::{LoopbackReceiver, ObservationReader, ReceiverError},
    selection::{SelectionMouseOutcome, ViewportSelection},
    state::{
        IterationItemObservation, IterationNodeObservation, LoopPassObservation, NodeObservation,
        NodeStatus, StateSnapshot,
    },
    traces::{TraceSnapshot, TraceView, TraceViewSnapshot},
};
use crossterm::{
    cursor::{Hide, Show},
    event::{
        DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
        MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use mf_runtime::{MAX_WORKFLOW_INPUT_BYTES, WorkflowArguments, WorkflowInputError};
use mf_telemetry::{
    description::WorkflowDescription, event::ScopePathEntry, identity::RunId,
    iteration::ItemIdentity,
};
use nix::{
    fcntl::{FcntlArg, OFlag, fcntl},
    sys::signal::Signal,
};
use process_wrap::std::{ChildWrapper, CommandWrap, ProcessGroup};
use ratatui::{
    Frame, Terminal, TerminalOptions, Viewport,
    backend::{Backend, CrosstermBackend},
    layout::{Constraint, Layout, Position, Rect},
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, Clear, Paragraph},
};
use signal_hook::{SigId, consts::SIGINT, flag, low_level::unregister};
use snafu::{IntoError, ResultExt, Snafu, ensure};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    env,
    fs::File,
    io::{self, IsTerminal, Read, Seek, SeekFrom, Write},
    os::{
        fd::AsFd,
        unix::{fs::OpenOptionsExt, process::ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_STDOUT_BYTES: u64 = 256 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 1024 * 1024;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Snafu)]
pub enum RunError {
    #[snafu(transparent)]
    Callback {
        source: mf_runtime::callback::CallbackError,
    },
    #[snafu(transparent)]
    StreamTransport { source: mf_runtime::StreamError },
    #[snafu(display("TUI requires terminal stdin and stderr"))]
    TerminalRequired,
    #[snafu(transparent)]
    ManifestContract {
        source: mf_runtime::WorkflowManifestError,
    },
    #[snafu(transparent)]
    Inputs { source: WorkflowInputError },
    #[snafu(transparent)]
    Arguments {
        source: mf_runtime::RunnerArgumentError,
    },
    #[snafu(display("{message}"))]
    Options { message: String },
    #[snafu(display("could not read workflow input file {path:?}: {source}"))]
    InputFile { path: PathBuf, source: io::Error },
    #[snafu(display("could not prepare private workflow arguments: {source}"))]
    ArgumentFile { source: io::Error },
    #[snafu(display("could not inspect workflow: {source}"))]
    Manifest { source: ManifestReadError },
    #[snafu(display("could not layout workflow graph: {source}"))]
    Graph { source: GraphError },
    #[snafu(display("could not create private stdout spool: {source}"))]
    Spool { source: io::Error },
    #[snafu(display("could not start local telemetry receiver: {source}"))]
    Receiver { source: ReceiverError },
    #[snafu(display("could not initialize terminal or receive input: {source}"))]
    Terminal { source: io::Error },
    #[snafu(display("could not launch workflow {path:?}: {source}"))]
    Spawn { path: PathBuf, source: io::Error },
    #[snafu(display("could not {operation}: {source}"))]
    Supervise {
        operation: &'static str,
        source: io::Error,
    },
}

#[derive(Clone, Debug, Default)]
pub struct RunOptions {
    /// Local diagnostic detail, capped at three.
    pub verbose: u8,
    pub inputs: Option<String>,
    pub inputs_file: Option<PathBuf>,
    pub arguments: Vec<std::ffi::OsString>,
}

struct PreparedLaunch {
    description: WorkflowDescription,
    arguments: Option<tempfile::NamedTempFile>,
}

fn option_error<T>(message: &str) -> Result<T, RunError> {
    OptionsSnafu {
        message: message.to_owned(),
    }
    .fail()
}

fn open_input_file(path: &Path) -> Result<File, RunError> {
    let open = || -> io::Result<File> {
        let file = File::options()
            .read(true)
            .custom_flags(OFlag::O_NONBLOCK.bits())
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular file",
            ));
        }
        Ok(file)
    };
    open().context(InputFileSnafu {
        path: path.to_owned(),
    })
}

impl RunOptions {
    pub fn parsed_workflow_arguments(
        &self,
        schema: &mf_runtime::WorkflowInputSchema,
    ) -> Result<WorkflowArguments, RunError> {
        if self.inputs.is_some() && self.inputs_file.is_some() {
            return option_error("--inputs and --inputs-file are mutually exclusive");
        }
        if !self.arguments.is_empty() && (self.inputs.is_some() || self.inputs_file.is_some()) {
            return option_error(
                "named workflow inputs cannot be combined with --inputs or --inputs-file",
            );
        }
        let arguments = if !self.arguments.is_empty() {
            WorkflowArguments::parse(self.arguments.clone(), schema)?
        } else if let Some(json) = &self.inputs {
            WorkflowArguments::from_json(json.as_bytes())?
        } else if let Some(path) = &self.inputs_file {
            let mut bytes = Vec::new();
            open_input_file(path)?
                .take(MAX_WORKFLOW_INPUT_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .context(InputFileSnafu { path: path.clone() })?;
            WorkflowArguments::from_json(&bytes)?
        } else {
            WorkflowArguments::default()
        };
        schema.validate_values(&arguments)?;
        Ok(arguments)
    }

    pub fn workflow_arguments(
        &self,
        schema: &mf_runtime::WorkflowInputSchema,
    ) -> Result<WorkflowArguments, RunError> {
        let arguments = self.parsed_workflow_arguments(schema)?;
        schema.validate(&arguments)?;
        Ok(arguments)
    }
}

fn prepare_launch(path: &Path, options: &RunOptions) -> Result<PreparedLaunch, RunError> {
    let manifest = read_manifest(path).context(ManifestSnafu)?;
    let arguments = options.workflow_arguments(&manifest.descriptor.input_schema)?;
    let description = manifest.description()?;
    let arguments = mf_runtime::resolve_workflow_inputs(
        &manifest.descriptor.input_schema,
        &arguments,
        |name| std::env::var_os(name),
    )?;
    let needs_stdin = manifest
        .descriptor
        .input_schema
        .stdin_owner(&arguments)?
        .is_some();
    if needs_stdin {
        return option_error(
            "TUI execution cannot supply workflow stdin; provide source parameters",
        );
    }
    let arguments = if !arguments.0.is_empty() {
        let bytes = serde_json::to_vec(&arguments).context(mf_runtime::WorkflowInputJsonSnafu)?;
        if bytes.len() > MAX_WORKFLOW_INPUT_BYTES {
            mf_runtime::WorkflowInputTooLargeSnafu {
                limit: MAX_WORKFLOW_INPUT_BYTES,
            }
            .fail()?;
        }
        let mut file = tempfile::NamedTempFile::new().context(ArgumentFileSnafu)?;
        file.write_all(&bytes)
            .and_then(|()| file.flush())
            .context(ArgumentFileSnafu)?;
        Some(file)
    } else {
        None
    };
    Ok(PreparedLaunch {
        description,
        arguments,
    })
}

pub fn run_executable(path: &Path) -> Result<u8, RunError> {
    run_executable_with_options(path, &RunOptions::default())
}

/// Whether the terminal presentation describes a launched workflow or a static preview.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presentation {
    /// A launched workflow whose observations arrive over the local receiver.
    Live,
    /// A compiled workflow inspected from its embedded manifest, without execution.
    Preview,
}

/// Inspect a compiled workflow graph without launching it.
///
/// The embedded manifest supplies the description, and the session state stays
/// empty, so the terminal shows node structure, routing, and bindings instead of
/// observed status. Startup inputs are irrelevant here and never validated.
pub fn preview_executable(path: &Path) -> Result<u8, RunError> {
    let description = read_manifest(path).context(ManifestSnafu)?.description()?;
    preview_description(description)
}

/// Interactive presentation of a described workflow that never executes.
struct PreviewSession {
    view: ObservationView,
    reader: ObservationReader,
    capture: CaptureView,
}

impl PreviewSession {
    fn new(description: WorkflowDescription) -> Result<Self, RunError> {
        let view = ObservationView::new(&description)?;
        let reader =
            ObservationReader::detached(description, RunId::new()).context(ReceiverSnafu)?;
        Ok(Self {
            view,
            reader,
            capture: CaptureView::default(),
        })
    }

    /// Draw the current frame. Nothing is observed, so elapsed time stays zero.
    fn draw<B: Backend>(&mut self, terminal: &mut Terminal<B>) -> Result<(), B::Error> {
        self.view.draw_observation(
            terminal,
            &self.reader,
            &self.capture,
            Duration::ZERO,
            None,
            Presentation::Preview,
        )
    }

    /// Apply one terminal event, returning the exit code when the session closes.
    fn handle<B: Backend>(
        &mut self,
        event: Event,
        terminal: &mut Terminal<B>,
    ) -> Result<Option<u8>, B::Error> {
        match event {
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                if self.view.handle_copy_key(&key) {
                    return Ok(None);
                }
                if quit_requested(&self.view, &key) {
                    return Ok(Some(0));
                }
                self.view.handle_key(key.code, &self.reader);
            }
            Event::Mouse(mouse) => self.view.handle_mouse(mouse),
            Event::Resize(width, height) => {
                terminal.resize(Rect::new(0, 0, width, height))?;
            }
            _ => {}
        }
        Ok(None)
    }

    fn handle_batch<B: Backend>(
        &mut self,
        events: &mut Vec<Event>,
        terminal: &mut Terminal<B>,
    ) -> Result<Option<u8>, B::Error> {
        for event in events.drain(..) {
            if let Some(code) = self.handle(event, terminal)? {
                return Ok(Some(code));
            }
        }
        Ok(None)
    }
}

/// Inspect an already described workflow graph without launching it.
///
/// Built-in Flows resolve to a description without a compiled executable, so the
/// description is the only input this presentation needs.
pub fn preview_description(description: WorkflowDescription) -> Result<u8, RunError> {
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return TerminalRequiredSnafu.fail();
    }
    let area = terminal_area().context(TerminalSnafu)?;
    let mut session = PreviewSession::new(description)?;
    let signal = SignalGuard::register().context(TerminalSnafu)?;
    let guard = TerminalGuard::enter().context(TerminalSnafu)?;
    let mut terminal = Terminal::with_options(
        CrosstermBackend::new(Box::new(io::stderr()) as Box<dyn Write>),
        TerminalOptions {
            viewport: Viewport::Fixed(area),
        },
    )
    .context(TerminalSnafu)?;
    let result = (|| {
        let mut input = crate::input::InputBatcher::default();
        let mut events = Vec::new();
        loop {
            session.draw(&mut terminal).context(TerminalSnafu)?;
            if signal.interrupted.swap(false, Ordering::Relaxed) {
                return Ok(0);
            }
            input
                .poll_batch(
                    Duration::from_millis(100),
                    || signal.interrupted.load(Ordering::Relaxed),
                    &mut events,
                )
                .context(TerminalSnafu)?;
            if let Some(code) = session
                .handle_batch(&mut events, &mut terminal)
                .context(TerminalSnafu)?
            {
                return Ok(code);
            }
        }
    })();
    *terminal.backend_mut() = CrosstermBackend::new(Box::new(io::sink()));
    drop(terminal);
    drop(guard);
    drop(signal);
    result
}

pub fn run_executable_with_options(path: &Path, options: &RunOptions) -> Result<u8, RunError> {
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return TerminalRequiredSnafu.fail();
    }
    let area = terminal_area().context(TerminalSnafu)?;
    let PreparedLaunch {
        description,
        arguments,
    } = prepare_launch(path, options)?;
    let mut view = ObservationView::new(&description)?;
    let signal = SignalGuard::register().context(TerminalSnafu)?;
    let guard = TerminalGuard::enter().context(TerminalSnafu)?;
    let mut terminal = Terminal::with_options(
        CrosstermBackend::new(Box::new(io::stderr()) as Box<dyn Write>),
        TerminalOptions {
            viewport: Viewport::Fixed(area),
        },
    )
    .context(TerminalSnafu)?;
    let result = (|| {
        let mut command = Command::new(path);
        for _ in 0..options.verbose.min(3) {
            command.arg("--verbose");
        }
        if let Some(arguments) = &arguments {
            command.arg("--inputs-file").arg(arguments.path());
        }
        let mut run = LocalRun::start(command, description, RunId::new(), MAX_STDOUT_BYTES)?;
        supervise(&mut run, &mut view, &mut terminal, &signal)
    })();
    *terminal.backend_mut() = CrosstermBackend::new(Box::new(io::sink()));
    drop(terminal);
    drop(guard);
    drop(signal);
    let outcome = result?;
    if let Some(error) = &outcome.capture_error {
        report(&format!("workflow stdout capture incomplete: {error}"));
    }
    let mut stdout = io::stdout().lock();
    let delivery = stdout
        .write_all(&outcome.stdout)
        .and_then(|()| stdout.flush());
    if let Err(error) = &delivery {
        report(&format!(
            "could not deliver captured workflow stdout: {error}"
        ));
    }
    if outcome.interrupted {
        return Ok(130);
    }
    let code = exit_code(outcome.status);
    Ok(if outcome.capture_error.is_some() || delivery.is_err() {
        if outcome.status.success() { 1 } else { code }
    } else {
        code
    })
}

#[derive(Clone)]
pub struct LocalObservation {
    pub reader: ObservationReader,
    capture: Arc<Mutex<Capture>>,
    started: Instant,
    completion: Arc<Mutex<Option<(ExitStatus, Instant)>>>,
}
impl LocalObservation {
    pub fn remote(reader: ObservationReader, elapsed: Duration) -> Self {
        let started = Instant::now()
            .checked_sub(elapsed)
            .unwrap_or_else(Instant::now);
        Self {
            reader,
            capture: Arc::new(Mutex::new(
                Capture::new(None).expect("empty remote capture initializes without spool"),
            )),
            started,
            completion: Arc::new(Mutex::new(None)),
        }
    }
    pub fn push_stderr(&self, text: &str) {
        self.capture
            .lock()
            .expect("capture lock was not poisoned")
            .store_stderr(text.as_bytes());
    }
    pub fn set_capture_error(&self, error: String) {
        self.capture
            .lock()
            .expect("capture lock was not poisoned")
            .error = Some(error);
    }
    pub fn mark_finished(&self, exit_code: Option<i32>, signal: Option<i32>, elapsed: Duration) {
        let raw = if let Some(sig) = signal {
            sig & 0x7f
        } else {
            (exit_code.unwrap_or(0) & 0xff) << 8
        };
        let status = ExitStatus::from_raw(raw);
        let at = self
            .started
            .checked_add(elapsed)
            .unwrap_or_else(Instant::now);
        *self
            .completion
            .lock()
            .expect("run completion was not poisoned") = Some((status, at));
        self.reader.finish_with_interruption(signal.is_some());
    }
    pub fn status(&self) -> Option<ExitStatus> {
        self.completion
            .lock()
            .expect("run completion was not poisoned")
            .map(|(status, _)| status)
    }
    pub fn elapsed(&self) -> Duration {
        self.completion
            .lock()
            .expect("run completion was not poisoned")
            .map_or_else(
                || self.started.elapsed(),
                |(_, at)| at.duration_since(self.started),
            )
    }
    pub fn capture_view(&self) -> CaptureView {
        self.capture
            .lock()
            .expect("capture lock was not poisoned")
            .view()
    }
}
pub struct LocalOutcome {
    pub status: ExitStatus,
    pub interrupted: bool,
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub capture_error: Option<String>,
    pub capture_failure: Option<Arc<CaptureFailure>>,
    pub call_events: mf_chat::CallEventCollector,
}

#[derive(Debug, Snafu)]
pub enum CaptureFailure {
    #[snafu(display("runner host RPC failed: {source}"))]
    Callback {
        #[snafu(source(from(mf_runtime::callback::CallbackError, Arc::new)))]
        source: Arc<mf_runtime::callback::CallbackError>,
    },
    #[snafu(display("invalid workflow output record: {source}"))]
    OutputRecord { source: serde_json::Error },
    #[snafu(display("workflow output consumer disconnected: {source}"))]
    OutputDelivery {
        source: std::sync::mpsc::TrySendError<mf_runtime::NodeValues>,
    },
    #[snafu(display("workflow output capture cancelled: {source}"))]
    OutputCancelled {
        #[snafu(source(from(mf_runtime::StreamError, Arc::new)))]
        source: Arc<mf_runtime::StreamError>,
    },
    #[snafu(display("workflow output capture stopped"))]
    OutputStopped,
    #[snafu(display("stdout {operation} failed: {source}"))]
    Io {
        operation: &'static str,
        #[snafu(source(from(io::Error, Arc::new)))]
        source: Arc<io::Error>,
    },
    #[snafu(display("stdout exceeded the {limit}-byte spool limit"))]
    SpoolLimit { limit: u64 },
    #[snafu(display("stdout pipe remained open after the drain deadline"))]
    OpenPipe,
}

#[derive(Default)]
struct NativeOutputDecoder {
    pending: Vec<u8>,
}

impl NativeOutputDecoder {
    fn feed(
        &mut self,
        bytes: &[u8],
        emit: &mut impl FnMut(mf_runtime::NodeValues) -> Result<(), CaptureFailure>,
    ) -> Result<(), CaptureFailure> {
        self.pending.extend_from_slice(bytes);
        while let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<_> = self.pending.drain(..=end).collect();
            Self::record(&line, emit)?;
        }
        Ok(())
    }

    fn finish(
        &mut self,
        emit: &mut impl FnMut(mf_runtime::NodeValues) -> Result<(), CaptureFailure>,
    ) -> Result<(), CaptureFailure> {
        Self::record(&std::mem::take(&mut self.pending), emit)
    }

    fn record(
        bytes: &[u8],
        emit: &mut impl FnMut(mf_runtime::NodeValues) -> Result<(), CaptureFailure>,
    ) -> Result<(), CaptureFailure> {
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        emit(mf_runtime::decode_unique_json(bytes).context(OutputRecordSnafu)?)
    }
}

struct StreamCaptureState {
    decoder: NativeOutputDecoder,
    sender: std::sync::mpsc::SyncSender<mf_runtime::NodeValues>,
    cancellation: mf_runtime::StreamCancellation,
}
pub enum InvocationIo {
    Standard(crate::runner::RunnerOutput),
    /// No argument file or stdout decoder: the consumer receives native business records.
    Hosted(mf_runtime::callback_rpc::HostedInputs),
}

pub struct LocalRun {
    cancellation: mf_runtime::StreamCancellation,
    records: Option<std::sync::mpsc::Receiver<mf_runtime::NodeValues>>,
    child: ChildGuard,
    rpc: Option<Server>,
    capture: CaptureWorker,
    receiver: LoopbackReceiver,
    started: Instant,
    exited: Option<(ExitStatus, Instant)>,
    interrupted_at: Option<Instant>,
    killed: bool,
    kill_error: Option<(io::Error, Instant)>,
    finished: bool,
    completion: Arc<Mutex<Option<(ExitStatus, Instant)>>>,
}
impl LocalRun {
    pub fn start(
        command: Command,
        description: WorkflowDescription,
        run_id: RunId,
        stdout_limit: u64,
    ) -> Result<Self, RunError> {
        Self::start_invocation(
            command,
            description,
            run_id,
            Default::default(),
            None,
            InvocationIo::Standard(crate::runner::RunnerOutput::Finite {
                limit: stdout_limit,
            }),
        )
    }

    pub fn start_stream(
        command: Command,
        description: WorkflowDescription,
        run_id: RunId,
        cancellation: mf_runtime::StreamCancellation,
    ) -> Result<Self, RunError> {
        Self::start_invocation(
            command,
            description,
            run_id,
            cancellation,
            None,
            InvocationIo::Standard(crate::runner::RunnerOutput::Records),
        )
    }

    pub fn start_with_tap(
        command: Command,
        description: WorkflowDescription,
        run_id: RunId,
        stdout_limit: u64,
        tap: Option<crate::receiver::OtlpTap>,
    ) -> Result<Self, RunError> {
        Self::start_invocation_with_tap(
            command,
            description,
            run_id,
            Default::default(),
            None,
            InvocationIo::Standard(crate::runner::RunnerOutput::Finite {
                limit: stdout_limit,
            }),
            tap,
        )
    }

    pub fn start_invocation(
        command: Command,
        description: WorkflowDescription,
        run_id: RunId,
        cancellation: mf_runtime::StreamCancellation,
        bindings: Option<(&CallbackSites, HostCallbacks)>,
        io: InvocationIo,
    ) -> Result<Self, RunError> {
        Self::start_invocation_with_tap(
            command,
            description,
            run_id,
            cancellation,
            bindings,
            io,
            None,
        )
    }

    pub fn start_invocation_with_tap(
        mut command: Command,
        description: WorkflowDescription,
        run_id: RunId,
        cancellation: mf_runtime::StreamCancellation,
        bindings: Option<(&CallbackSites, HostCallbacks)>,
        io: InvocationIo,
        tap: Option<crate::receiver::OtlpTap>,
    ) -> Result<Self, RunError> {
        use crate::runner::RunnerOutput;
        if let Some(error) = cancellation.failure() {
            return Err(error.into());
        }
        let (spool_limit, inputs) = match io {
            InvocationIo::Standard(RunnerOutput::Finite { limit }) => (Some(limit), None),
            InvocationIo::Standard(RunnerOutput::Records) => (None, None),
            InvocationIo::Hosted(inputs) => (None, Some(inputs)),
        };
        let hosted = inputs.is_some();
        let capture = Arc::new(Mutex::new(Capture::new(spool_limit).context(SpoolSnafu)?));
        let empty = CallbackSites::new();
        let (sites, callbacks) = bindings.unwrap_or_else(|| (&empty, HostCallbacks::new()));
        let mut session = HostSession {
            callbacks,
            inputs,
            ..Default::default()
        };
        let (sender, records) = spool_limit
            .is_none()
            .then(|| std::sync::mpsc::sync_channel(64))
            .unzip();
        let mut stream = None;
        if let Some(sender) = sender {
            if hosted {
                session.output = Some(Box::new(move |record, cancel| {
                    send_record(&sender, record, cancel, || false)
                        .boxed()
                        .context(mf_runtime::callback::HandlerSnafu)
                }));
                let diagnostics = capture.clone();
                session.diagnostics = Some(Box::new(move |value, _| {
                    let level = match value.level {
                        mf_runtime::DiagnosticLevel::Warning => "warning",
                        mf_runtime::DiagnosticLevel::Error => "error",
                    };
                    diagnostics
                        .lock()
                        .unwrap()
                        .store_stderr(format!("{level}: {}\n", value.message).as_bytes());
                    Ok(())
                }));
            } else {
                stream = Some(StreamCaptureState {
                    decoder: Default::default(),
                    sender,
                    cancellation: cancellation.clone(),
                });
            }
        }
        let listener = Listener::prepare_session(&mut command, sites, session)?;
        let receiver =
            LoopbackReceiver::bind_with_tap(description, run_id, tap).context(ReceiverSnafu)?;
        command
            .stdin(Stdio::null())
            .stdout(if hosted {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .stderr(Stdio::piped());
        for (name, _) in env::vars_os() {
            if name.to_string_lossy().starts_with("OTEL_EXPORTER_OTLP_") {
                command.env_remove(name);
            }
        }
        command
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", receiver.endpoint())
            .env("MF_RUN_ID", run_id.to_string());
        if !command
            .get_envs()
            .any(|(name, _)| name == mf_telemetry::SNAPSHOT_CAPTURE_ENV)
        {
            command.env(mf_telemetry::SNAPSHOT_CAPTURE_ENV, "1");
        }
        let path = PathBuf::from(command.get_program());
        let mut command = CommandWrap::from(command);
        command.wrap(ProcessGroup::leader());
        let mut child = ChildGuard::new(command.spawn().context(SpawnSnafu { path })?);
        let diagnostics = capture.clone();
        let rpc = listener
            .map(|listener| {
                listener.start(child.child.id(), &cancellation, move |error| {
                    diagnostics
                        .lock()
                        .unwrap()
                        .record_failure(CallbackSnafu.into_error(error));
                })
            })
            .transpose()?;
        capture
            .lock()
            .expect("capture lock was not poisoned")
            .attach(&mut child.child)
            .context(SuperviseSnafu {
                operation: "attach workflow output pipes",
            })?;
        Ok(Self {
            cancellation,
            records,
            child,
            rpc,
            capture: CaptureWorker::start(capture, stream),
            receiver,
            started: Instant::now(),
            exited: None,
            interrupted_at: None,
            killed: false,
            kill_error: None,
            finished: false,
            completion: Arc::new(Mutex::new(None)),
        })
    }
    pub fn try_record(&self) -> Result<mf_runtime::NodeValues, std::sync::mpsc::TryRecvError> {
        self.records
            .as_ref()
            .ok_or(std::sync::mpsc::TryRecvError::Disconnected)?
            .try_recv()
    }

    pub fn observation(&self) -> LocalObservation {
        LocalObservation {
            reader: self.receiver.reader(),
            capture: Arc::clone(&self.capture.capture),
            started: self.started,
            completion: Arc::clone(&self.completion),
        }
    }
    pub fn cancel(&mut self) {
        if !self.finished && self.interrupted_at.is_none() {
            self.capture.cancel();
            if let Some(rpc) = &self.rpc {
                rpc.cancel();
            }
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(self.child.child.id() as i32),
                Signal::SIGINT,
            );
            self.interrupted_at = Some(Instant::now());
        }
    }
    pub fn poll(&mut self) -> Result<Option<LocalOutcome>, RunError> {
        if self.finished {
            return Ok(None);
        }
        if self.cancellation.failure().is_some() && self.interrupted_at.is_none() {
            self.cancel();
        }
        if self.exited.is_none()
            && let Some(status) = self.child.child.try_wait().context(SuperviseSnafu {
                operation: "poll workflow process group",
            })?
        {
            self.exited = Some((status, Instant::now()));
        }
        if self.exited.is_some() {
            self.kill_error = None;
        } else if self
            .kill_error
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() >= DRAIN_TIMEOUT)
        {
            let (source, _) = self.kill_error.take().expect("termination failure exists");
            return Err(source).context(SuperviseSnafu {
                operation: "terminate workflow process group",
            });
        }
        let view = self.capture.view();
        if ((view.error.is_some() && self.interrupted_at.is_none())
            || self
                .interrupted_at
                .is_some_and(|at| at.elapsed() >= INTERRUPT_TIMEOUT))
            && !self.killed
            && self.exited.is_none()
        {
            if let Err(error) = self.child.child.start_kill() {
                // Signalling a disappearing group can fail before its leader is ready to reap.
                self.kill_error = Some((error, Instant::now()));
            }
            self.killed = true;
        }
        let Some((status, at)) = self.exited else {
            return Ok(None);
        };
        if !self.capture.is_stopped()
            && (view.stdout_open || view.stderr_open || self.capture.processing())
            && (at.elapsed() < DRAIN_TIMEOUT || self.capture.records_pending())
        {
            return Ok(None);
        }
        // Reap descendants even when they have already closed their inherited streams.
        let _ = self.child.child.start_kill();
        self.capture.stop();
        // Do not hold the capture lock while joining a worker that may report a failure.
        let rpc_error = self.rpc.take().and_then(|server| {
            if status.success() && self.interrupted_at.is_none() {
                server.finish().err()
            } else {
                None
            }
        });
        let mut capture = self
            .capture
            .capture
            .lock()
            .expect("capture lock was not poisoned");
        if let Some(error) = rpc_error {
            capture.record_failure(CallbackSnafu.into_error(error));
        }
        if self.interrupted_at.is_none() && capture.stdout.is_some() {
            capture.record_failure(OpenPipeSnafu.build());
        }
        capture.stdout = None;
        capture.stderr = None;
        let mut stdout = Vec::new();
        if let Some(spool) = &mut capture.spool {
            spool.seek(SeekFrom::Start(0)).context(SuperviseSnafu {
                operation: "seek captured workflow output",
            })?;
            spool.read_to_end(&mut stdout).context(SuperviseSnafu {
                operation: "read captured workflow output",
            })?;
        }
        self.receiver
            .finish_with_interruption(self.interrupted_at.is_some());
        let outcome = LocalOutcome {
            status,
            interrupted: self.interrupted_at.is_some(),
            stdout,
            stderr: capture.stderr_display(),
            capture_error: capture.error.clone(),
            capture_failure: capture.failure.clone(),
            call_events: self.receiver.reader().call_events(),
        };
        self.child.running = false;
        *self
            .completion
            .lock()
            .expect("run completion was not poisoned") = Some((status, at));
        self.finished = true;
        Ok(Some(outcome))
    }
}

pub fn terminal_area() -> io::Result<Rect> {
    let size = rustix::termios::tcgetwinsize(io::stderr()).map_err(io::Error::from)?;
    if size.ws_col == 0 || size.ws_row == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "terminal has no usable size",
        ));
    }
    Ok(Rect::new(0, 0, size.ws_col, size.ws_row))
}

fn report(message: &str) {
    let _ = writeln!(io::stderr().lock(), "{message}");
}

fn exit_code(status: ExitStatus) -> u8 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .and_then(|code| u8::try_from(code).ok())
        .unwrap_or(1)
}

pub struct SignalGuard {
    pub interrupted: Arc<AtomicBool>,
    id: SigId,
}

impl SignalGuard {
    pub fn register() -> io::Result<Self> {
        let interrupted = Arc::new(AtomicBool::new(false));
        let id = flag::register(SIGINT, Arc::clone(&interrupted))?;
        Ok(Self { interrupted, id })
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        unregister(self.id);
    }
}

pub struct TerminalGuard;

impl TerminalGuard {
    pub fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let guard = Self;
        enter_screen(&mut io::stderr())?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        restore_screen(&mut io::stderr());
    }
}

fn enter_screen(writer: &mut impl Write) -> io::Result<()> {
    execute!(writer, EnterAlternateScreen, Hide, EnableMouseCapture)
}

fn restore_screen(writer: &mut impl Write) {
    // Attempt every restoration even when an earlier write fails. The guard is
    // alive during setup as well, so partial initialization uses this path too.
    let _ = execute!(writer, DisableMouseCapture);
    let _ = execute!(writer, Show);
    let _ = execute!(writer, LeaveAlternateScreen);
}

struct ChildGuard {
    child: Box<dyn ChildWrapper>,
    running: bool,
}

impl ChildGuard {
    fn new(child: Box<dyn ChildWrapper>) -> Self {
        Self {
            child,
            running: true,
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.running {
            let _ = self.child.start_kill();
        }
        let _ = self.child.wait();
    }
}

struct Capture {
    stdout: Option<std::process::ChildStdout>,
    stderr: Option<std::process::ChildStderr>,
    spool: Option<File>,
    written: u64,
    limit: u64,
    stderr_tail: VecDeque<u8>,
    stderr_dropped: u64,
    error: Option<String>,
    failure: Option<Arc<CaptureFailure>>,
    record_bytes: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
pub struct CaptureView {
    pub stdout_open: bool,
    pub stderr_open: bool,
    pub stderr_tail: String,
    pub stderr_dropped: u64,
    pub error: Option<String>,
}

fn send_record(
    sender: &std::sync::mpsc::SyncSender<mf_runtime::NodeValues>,
    mut values: mf_runtime::NodeValues,
    cancellation: &mf_runtime::StreamCancellation,
    stopped: impl Fn() -> bool,
) -> Result<(), CaptureFailure> {
    loop {
        ensure!(!stopped(), OutputStoppedSnafu);
        if let Some(error) = cancellation.failure() {
            return Err(error).context(OutputCancelledSnafu);
        }
        match sender.try_send(values) {
            Ok(()) => return Ok(()),
            Err(std::sync::mpsc::TrySendError::Full(pending)) => values = pending,
            Err(error) => return Err(error).context(OutputDeliverySnafu),
        }
        thread::sleep(Duration::from_millis(10));
    }
}

struct CaptureWorker {
    capture: Arc<Mutex<Capture>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    record_processing: Arc<AtomicBool>,
    record_mode: bool,
    progress: Arc<Mutex<Instant>>,
}

impl CaptureWorker {
    fn start(capture: Arc<Mutex<Capture>>, mut stream: Option<StreamCaptureState>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let processing = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Mutex::new(Instant::now()));
        let record_mode = stream.is_some();
        let shared_capture = Arc::clone(&capture);
        let shared_stop = Arc::clone(&stop);
        let shared_processing = Arc::clone(&processing);
        let shared_progress = Arc::clone(&progress);
        let worker = thread::spawn(move || {
            let mut codec_done = stream.is_none();
            while !shared_stop.load(Ordering::Relaxed) {
                let (mut bytes, open, stdout_closed, process_records) = {
                    let mut capture = shared_capture
                        .lock()
                        .expect("capture lock was not poisoned");
                    capture.drain();
                    let bytes = std::mem::take(&mut capture.record_bytes);
                    let stdout_closed = capture.stdout.is_none();
                    let process_records = !codec_done && (!bytes.is_empty() || stdout_closed);
                    if process_records {
                        shared_processing.store(true, Ordering::Release);
                    }
                    (
                        bytes,
                        capture.stdout.is_some() || capture.stderr.is_some(),
                        stdout_closed,
                        process_records,
                    )
                };
                if process_records {
                    let stream = stream.as_mut().expect("stream codec exists");
                    let mut emit = |values| -> Result<(), CaptureFailure> {
                        send_record(&stream.sender, values, &stream.cancellation, || {
                            shared_stop.load(Ordering::Relaxed)
                        })?;
                        *shared_progress.lock().unwrap() = Instant::now();
                        Ok(())
                    };
                    let mut result = stream.decoder.feed(&bytes, &mut emit);
                    if result.is_ok() && stdout_closed {
                        result = stream.decoder.finish(&mut emit);
                        codec_done = true;
                    }
                    if let Err(error) = result {
                        codec_done = true;
                        shared_capture.lock().unwrap().record_failure(error);
                    }
                    shared_processing.store(false, Ordering::Release);
                }
                if !bytes.is_empty() {
                    *shared_progress.lock().unwrap() = Instant::now();
                    bytes.clear();
                    shared_capture
                        .lock()
                        .expect("capture lock was not poisoned")
                        .record_bytes = bytes;
                }
                if !open {
                    break;
                }
                thread::sleep(Duration::from_millis(1));
            }
        });
        Self {
            capture,
            stop,
            worker: Some(worker),
            record_processing: processing,
            record_mode,
            progress,
        }
    }

    fn cancel(&self) {
        if self.record_mode {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn processing(&self) -> bool {
        self.record_processing.load(Ordering::Acquire)
    }

    fn records_pending(&self) -> bool {
        self.record_mode
            && (self.processing() || self.progress.lock().unwrap().elapsed() < DRAIN_TIMEOUT)
    }

    fn view(&self) -> CaptureView {
        self.capture
            .lock()
            .expect("capture lock was not poisoned")
            .view()
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for CaptureWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Capture {
    fn record_failure(&mut self, error: CaptureFailure) {
        self.error.get_or_insert_with(|| error.to_string());
        self.failure.get_or_insert_with(|| Arc::new(error));
    }
    fn view(&self) -> CaptureView {
        CaptureView {
            stdout_open: self.stdout.is_some(),
            stderr_open: self.stderr.is_some(),
            stderr_tail: self.stderr_display(),
            stderr_dropped: self.stderr_dropped,
            error: self.error.clone(),
        }
    }

    fn new(spool_limit: Option<u64>) -> io::Result<Self> {
        Ok(Self {
            stdout: None,
            stderr: None,
            spool: spool_limit.map(|_| tempfile::tempfile()).transpose()?,
            written: 0,
            limit: spool_limit.unwrap_or(0).min(MAX_STDOUT_BYTES),
            stderr_tail: VecDeque::new(),
            stderr_dropped: 0,
            error: None,
            failure: None,
            record_bytes: Vec::new(),
        })
    }

    fn attach(&mut self, child: &mut Box<dyn ChildWrapper>) -> io::Result<()> {
        self.stdout = child.stdout().take();
        if let Some(stdout) = &self.stdout {
            set_nonblocking(stdout)?;
        }
        let stderr = child.stderr().take().expect("stderr was piped");
        set_nonblocking(&stderr)?;
        self.stderr = Some(stderr);
        Ok(())
    }

    fn drain(&mut self) {
        let mut bytes = [0u8; 8192];
        for _ in 0..8 {
            let Some(stdout) = self.stdout.as_mut() else {
                break;
            };
            match stdout.read(&mut bytes) {
                Ok(0) => {
                    self.stdout = None;
                    break;
                }
                Ok(len) => self.store_stdout(&bytes[..len]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    self.record_failure(IoSnafu { operation: "read" }.into_error(error));
                    self.stdout = None;
                    break;
                }
            }
        }
        for _ in 0..8 {
            let Some(stderr) = self.stderr.as_mut() else {
                break;
            };
            match stderr.read(&mut bytes) {
                Ok(0) => {
                    self.stderr = None;
                    break;
                }
                Ok(len) => self.store_stderr(&bytes[..len]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    self.store_stderr(format!("\nstderr read failed: {error}").as_bytes());
                    self.stderr = None;
                    break;
                }
            }
        }
    }

    fn store_stdout(&mut self, bytes: &[u8]) {
        if self.error.is_some() {
            return;
        }
        let Some(spool) = &mut self.spool else {
            self.record_bytes.extend_from_slice(bytes);
            return;
        };
        let allowed = (self.limit - self.written).min(bytes.len() as u64) as usize;
        if let Err(error) = spool.write_all(&bytes[..allowed]) {
            self.record_failure(
                IoSnafu {
                    operation: "spool write",
                }
                .into_error(error),
            );
            return;
        }
        self.written += allowed as u64;
        if allowed < bytes.len() {
            self.record_failure(SpoolLimitSnafu { limit: self.limit }.build());
        }
    }

    fn store_stderr(&mut self, bytes: &[u8]) {
        let excess = self
            .stderr_tail
            .len()
            .saturating_add(bytes.len())
            .saturating_sub(MAX_STDERR_BYTES);
        for _ in 0..excess.min(self.stderr_tail.len()) {
            self.stderr_tail.pop_front();
        }
        self.stderr_dropped = self.stderr_dropped.saturating_add(excess as u64);
        self.stderr_tail.extend(
            bytes[bytes.len().saturating_sub(MAX_STDERR_BYTES)..]
                .iter()
                .copied(),
        );
    }

    fn stderr_display(&self) -> String {
        let bytes: Vec<_> = self.stderr_tail.iter().rev().take(2048).copied().collect();
        let text =
            String::from_utf8_lossy(&bytes.into_iter().rev().collect::<Vec<_>>()).into_owned();
        text.chars()
            .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
            .collect()
    }
}

fn set_nonblocking(fd: impl AsFd) -> io::Result<()> {
    let flags = OFlag::from_bits_truncate(fcntl(&fd, FcntlArg::F_GETFL)?);
    fcntl(&fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
    Ok(())
}

#[derive(Default)]
struct ViewState {
    graph_notice: Option<String>,
    minimap_hidden: bool,
    latest_node_sequence: Option<mf_telemetry::Count>,
    latest_iteration_revision: u64,
    iteration_items: BTreeMap<Vec<String>, ItemIdentity>,
    reveal_selected: bool,
    graph_size: Option<(u16, u16)>,
    mouse_graph: Rect,
    mouse_overlays: Vec<Rect>,
    pips: RefCell<PipGrid>,
    details_visible: bool,
    help_visible: bool,
    traces: TraceView,
    path: Vec<String>,
    offset: (u32, u32),
    selected: usize,
    pass_offset: usize,
    pass_offsets: BTreeMap<Vec<String>, usize>,
    details_offset: usize,
    details_height: usize,
    copy_notice: Option<String>,
}

impl ViewState {
    fn follow_latest(&mut self, snapshot: &StateSnapshot, layout: &GraphLayout) {
        if let Some(latest) = &snapshot.iterations.latest_node_event
            && latest.revision > snapshot.latest_node_revision
        {
            if latest.revision <= self.latest_iteration_revision {
                return;
            }
            self.latest_iteration_revision = latest.revision;
            let offsets = self.history_offsets();
            if self.pass_offset != 0
                || self.traces.visible
                || (1..=latest.context.body_path.len()).any(|depth| {
                    offsets
                        .get(&latest.context.body_path[..depth])
                        .is_some_and(|offset| *offset != 0)
                })
            {
                return;
            }
            let mut path = if latest
                .context
                .parent_path
                .iter()
                .any(mf_telemetry::event::ScopePathEntry::is_flow)
            {
                runtime_static_owner_path(&latest.context.parent_path)
            } else if latest
                .node
                .path
                .iter()
                .any(mf_telemetry::event::ScopePathEntry::is_flow)
            {
                [
                    latest.context.iteration_path.clone(),
                    runtime_static_owner_path(&latest.node.path),
                ]
                .concat()
            } else {
                let mut path = latest.context.body_path.clone();
                path.push(latest.node.id.clone());
                path
            };
            while let Some(id) = path.pop() {
                if let Some(selected) = layout.display_index_for_scoped_node(&path, &id) {
                    self.iteration_items
                        .insert(latest.context.iteration_path.clone(), latest.context.item());
                    self.selected = selected;
                    self.sync_scope(layout);
                    self.details_offset = 0;
                    self.reveal_selected = true;
                    break;
                }
            }
            return;
        }
        let Some(latest) = &snapshot.latest_node_event else {
            return;
        };
        if self
            .latest_node_sequence
            .is_some_and(|sequence| sequence >= latest.sequence)
        {
            return;
        }
        self.latest_node_sequence = Some(latest.sequence);
        if self.pass_offset != 0 || self.traces.visible {
            return;
        }
        let mut path = runtime_static_owner_path(&latest.node.path);
        let offsets = self.history_offsets();
        if (1..=path.len()).any(|depth| {
            offsets
                .get(&path[..depth])
                .is_some_and(|offset| *offset != 0)
        }) {
            return;
        }
        if !latest
            .node
            .path
            .iter()
            .any(mf_telemetry::event::ScopePathEntry::is_flow)
        {
            path.push(latest.node.id.clone());
        }
        let selected = loop {
            let Some(id) = path.pop() else {
                break None;
            };
            if let Some(selected) = layout.display_index_for_scoped_node(&path, &id) {
                break Some(selected);
            }
        };
        if let Some(selected) = selected {
            if self.selected != selected {
                self.details_offset = 0;
            }
            self.selected = selected;
            self.sync_scope(layout);
            self.reveal_selected = true;
        }
    }

    fn sync_scope(&mut self, layout: &GraphLayout) {
        let path = layout.node_path(self.selected);
        if self.path != path {
            self.pass_offsets
                .insert(self.path.clone(), self.pass_offset);
            self.path = path.to_vec();
            self.pass_offset = self.pass_offsets.get(path).copied().unwrap_or_default();
            self.details_offset = 0;
        }
    }

    fn reveal(&mut self, layout: &GraphLayout, area: Rect) {
        let size = (area.width, area.height);
        if (self.reveal_selected || self.graph_size != Some(size))
            && area.width > 0
            && area.height > 0
        {
            if let Some(node) = layout.nodes().get(self.selected) {
                self.offset = scroll_into_view(self.offset, node.rect, size);
            }
            self.reveal_selected = false;
        }
        self.graph_size = Some(size);
    }

    fn handle_help(&mut self, key: KeyCode) -> bool {
        if key == KeyCode::Char('?') {
            self.help_visible = !self.help_visible;
            return true;
        }
        if self.help_visible {
            if matches!(key, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')) {
                self.help_visible = false;
            }
            return true;
        }
        false
    }

    fn pass<'a>(&self, snapshot: &'a StateSnapshot) -> Option<&'a LoopPassObservation> {
        scope_pass(snapshot, &self.path, &self.history_offsets())
    }

    fn history_offsets(&self) -> BTreeMap<Vec<String>, usize> {
        let mut offsets = self.pass_offsets.clone();
        offsets.insert(self.path.clone(), self.pass_offset);
        offsets
    }

    pub fn handle_key(
        &mut self,
        key: KeyCode,
        snapshot: &StateSnapshot,
        root: &GraphLayout,
        traces: &TraceSnapshot,
        logs: &LogSnapshot,
    ) {
        if self.traces.handle_key(key, traces, logs) {
            return;
        }
        match key {
            KeyCode::Char('d') => self.details_visible = !self.details_visible,
            KeyCode::Char('m') => self.minimap_hidden = !self.minimap_hidden,
            KeyCode::Esc if self.details_visible => self.details_visible = false,
            KeyCode::PageDown if self.details_visible => {
                self.details_offset = self
                    .details_offset
                    .saturating_add(self.details_height.max(1))
            }
            KeyCode::PageUp if self.details_visible => {
                self.details_offset = self
                    .details_offset
                    .saturating_sub(self.details_height.max(1))
            }
            KeyCode::Char('[' | ']') => {
                let items = iteration_scope_items(snapshot, &self.path, &self.history_offsets());
                if let Some(first) = items.first() {
                    let owner = first.iteration_path.clone();
                    let selected = self.iteration_items.get(&owner);
                    let current = selected
                        .and_then(|id| items.iter().position(|item| &item.identity == id))
                        .unwrap_or(items.len() - 1);
                    let next = if key == KeyCode::Char('[') {
                        current.saturating_sub(1)
                    } else {
                        (current + 1).min(items.len() - 1)
                    };
                    self.iteration_items
                        .insert(owner.clone(), items[next].identity.clone());
                    let offset = items.len() - next - 1;
                    self.pass_offsets.insert(owner, offset);
                    self.pass_offset = offset;
                } else if key == KeyCode::Char('[') {
                    let count = scope_passes(snapshot, &self.path, &self.history_offsets()).len();
                    let previous = self.pass_offset;
                    self.pass_offset = (self.pass_offset + 1).min(count.saturating_sub(1));
                    if self.pass_offset != previous {
                        self.clear_iteration_history(snapshot);
                    }
                } else {
                    let previous = self.pass_offset;
                    self.pass_offset = self.pass_offset.saturating_sub(1);
                    if self.pass_offset != previous {
                        self.clear_iteration_history(snapshot);
                    }
                }
            }
            _ => {
                let nodes = root.nodes().len();
                let previous = self.selected;
                navigate(key, &mut self.offset, &mut self.selected, nodes);
                if matches!(
                    key,
                    KeyCode::Tab | KeyCode::BackTab | KeyCode::Char('j' | 'k')
                ) {
                    self.reveal_selected = true;
                }
                if previous != self.selected {
                    self.details_offset = 0;
                    self.sync_scope(root);
                }
            }
        }
    }

    fn handle_mouse(&mut self, event: MouseEvent, layout: &GraphLayout) {
        let position = Position::new(event.column, event.row);
        if self.help_visible
            || self.traces.visible
            || !self.mouse_graph.contains(position)
            || self
                .mouse_overlays
                .iter()
                .any(|area| area.contains(position))
        {
            return;
        }
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let x = self
                    .offset
                    .0
                    .saturating_add(u32::from(event.column - self.mouse_graph.x));
                let y = self
                    .offset
                    .1
                    .saturating_add(u32::from(event.row - self.mouse_graph.y));
                // Match paint order: inline children are drawn over their enclosing owner.
                if let Some(selected) = layout.nodes().iter().rposition(|node| {
                    let rect = node.rect;
                    x >= rect.x
                        && x < rect.x.saturating_add(rect.width)
                        && y >= rect.y
                        && y < rect.y.saturating_add(rect.height)
                }) {
                    self.selected = selected;
                    self.sync_scope(layout);
                    self.details_offset = 0;
                    // A clipped node can be selected without moving the canvas.
                    self.reveal_selected = false;
                }
            }
            MouseEventKind::ScrollUp => self.offset.1 = self.offset.1.saturating_sub(2),
            MouseEventKind::ScrollDown => self.offset.1 = self.offset.1.saturating_add(2),
            MouseEventKind::ScrollLeft => self.offset.0 = self.offset.0.saturating_sub(4),
            MouseEventKind::ScrollRight => self.offset.0 = self.offset.0.saturating_add(4),
            _ => {}
        }
    }

    fn clear_iteration_history(&mut self, snapshot: &StateSnapshot) {
        for item in &snapshot.iterations.items {
            let owner = &item.iteration_path;
            if owner.starts_with(&self.path) && owner.len() > self.path.len() {
                self.iteration_items.remove(owner);
                self.pass_offsets.retain(|path, _| !path.starts_with(owner));
            }
        }
    }
}

/// Whether the key asks to leave the terminal presentation.
fn quit_requested(view: &ObservationView, key: &crossterm::event::KeyEvent) -> bool {
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return true;
    }
    !view.state.help_visible
        && (matches!(key.code, KeyCode::Char('q') | KeyCode::Enter)
            || (key.code == KeyCode::Esc
                && !view.can_collapse_body()
                && !view.state.traces.visible
                && !view.state.details_visible))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SuperviseControl {
    Continue,
    Cancel,
    Exit,
}

fn handle_supervise_events<B: Backend>(
    events: &mut Vec<Event>,
    view: &mut ObservationView,
    reader: &ObservationReader,
    finished: bool,
    terminal: &mut Terminal<B>,
) -> Result<SuperviseControl, B::Error> {
    let mut cancel = false;
    for event in events.drain(..) {
        match event {
            Event::Key(key) => {
                if view.handle_copy_key(&key) {
                    continue;
                }
                if quit_requested(view, &key) && finished {
                    return Ok(SuperviseControl::Exit);
                }
                if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    cancel = true;
                } else {
                    view.handle_key(key.code, reader);
                }
            }
            Event::Mouse(mouse) => view.handle_mouse(mouse),
            Event::Resize(width, height) => {
                terminal.resize(Rect::new(0, 0, width, height))?;
            }
            _ => {}
        }
    }
    Ok(if cancel {
        SuperviseControl::Cancel
    } else {
        SuperviseControl::Continue
    })
}

fn supervise(
    run: &mut LocalRun,
    view: &mut ObservationView,
    terminal: &mut Terminal<CrosstermBackend<Box<dyn Write>>>,
    signal: &SignalGuard,
) -> Result<LocalOutcome, RunError> {
    let mut outcome = None;
    let observation = run.observation();
    let mut input = crate::input::InputBatcher::default();
    let mut events = Vec::new();
    loop {
        if outcome.is_none() {
            outcome = run.poll()?;
        }
        if signal.interrupted.swap(false, Ordering::Relaxed) {
            if let Some(outcome) = outcome {
                return Ok(outcome);
            }
            run.cancel();
        }
        view.draw(terminal, &observation)?;
        input
            .poll_batch(
                view.frame_wait(Duration::from_millis(100)),
                || signal.interrupted.load(Ordering::Relaxed),
                &mut events,
            )
            .context(TerminalSnafu)?;
        match handle_supervise_events(
            &mut events,
            view,
            &observation.reader,
            outcome.is_some(),
            terminal,
        )
        .context(TerminalSnafu)?
        {
            SuperviseControl::Continue => {}
            SuperviseControl::Cancel => run.cancel(),
            SuperviseControl::Exit => return Ok(outcome.expect("finished run has outcome")),
        }
    }
}

fn navigate(key: KeyCode, offset: &mut (u32, u32), selected: &mut usize, nodes: usize) {
    match key {
        KeyCode::Left => offset.0 = offset.0.saturating_sub(4),
        KeyCode::Right => offset.0 = offset.0.saturating_add(4),
        KeyCode::Up => offset.1 = offset.1.saturating_sub(2),
        KeyCode::Down => offset.1 = offset.1.saturating_add(2),
        KeyCode::Char('f') => *offset = (0, 0),
        KeyCode::Tab | KeyCode::Char('j') => *selected = (*selected + 1) % nodes.max(1),
        KeyCode::BackTab | KeyCode::Char('k') => {
            *selected = (*selected + nodes.max(1) - 1) % nodes.max(1)
        }
        _ => {}
    }
}

fn scroll_into_view(offset: (u32, u32), node: GraphRect, size: (u16, u16)) -> (u32, u32) {
    fn axis(offset: u32, start: u32, length: u32, visible: u16) -> u32 {
        let visible = u32::from(visible);
        if visible == 0 {
            offset
        } else if start < offset || length > visible {
            start
        } else {
            offset.max(start.saturating_add(length).saturating_sub(visible))
        }
    }
    (
        axis(offset.0, node.x, node.width, size.0),
        axis(offset.1, node.y, node.height, size.1),
    )
}

fn running_display_nodes(layout: &GraphLayout, observations: &[NodeObservation]) -> Vec<usize> {
    let running: Vec<_> = (0..layout.nodes().len())
        .filter(|display| {
            layout.sources(*display).iter().any(|source| {
                let expected = layout.all_nodes().get(*source);
                observations
                    .get(*source)
                    .filter(|observation| {
                        expected.is_some_and(|expected| expected.id == observation.id)
                    })
                    .is_some_and(|observation| observation.status == NodeStatus::Running)
            })
        })
        .collect();
    // A running body and its active descendants represent the same branch of execution.
    let active_bodies: BTreeSet<_> = running
        .iter()
        .flat_map(|display| {
            let path = layout.node_path(*display);
            (0..path.len()).map(move |depth| {
                (
                    &path[..depth],
                    ScopePathEntry::binding_owner(&path[depth])
                        .unwrap_or_else(|| path[depth].clone()),
                )
            })
        })
        .collect();
    running
        .into_iter()
        .filter(|display| {
            !layout.is_open_body(*display)
                || !active_bodies.contains(&(
                    layout.node_path(*display),
                    layout.nodes()[*display].id.clone(),
                ))
        })
        .collect()
}

fn centered_offset(node: GraphRect, size: (u16, u16)) -> (u32, u32) {
    (
        node.x
            .saturating_add(node.width / 2)
            .saturating_sub(u32::from(size.0) / 2),
        node.y
            .saturating_add(node.height / 2)
            .saturating_sub(u32::from(size.1) / 2),
    )
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum PipKey {
    Static(Vec<String>, String),
    Iteration(ItemIdentity, Vec<ScopePathEntry>, String),
    Call(Option<u64>, Vec<ScopePathEntry>, String),
}

struct ExecutionPip<'a> {
    key: PipKey,
    display: usize,
    title: String,
    source: PipSource<'a>,
}

enum PipSource<'a> {
    Static,
    Iteration {
        item: &'a IterationItemObservation,
        observed: &'a IterationNodeObservation,
    },
    Call {
        path: Vec<String>,
        nodes: Arc<[NodeObservation]>,
    },
}

impl ExecutionPip<'_> {
    fn observations(
        &self,
        layout: &GraphLayout,
        observations: &[NodeObservation],
    ) -> Option<Vec<NodeObservation>> {
        if matches!(self.source, PipSource::Static) {
            return None;
        }
        let mut nodes = observations.to_vec();
        for (source, target) in nodes.iter_mut().enumerate() {
            let path = layout.source_path(source);
            let described = &layout.all_nodes()[source];
            match &self.source {
                PipSource::Iteration { item, observed }
                    if path == observed.path
                        && observed.runtime_path.iter().any(ScopePathEntry::is_flow) =>
                {
                    *target = item
                        .nodes
                        .iter()
                        .find(|node| {
                            node.path == path
                                && node.runtime_path == observed.runtime_path
                                && node.node.id == described.id
                        })
                        .map_or_else(
                            || NodeObservation::pending(&described.id, &described.kind),
                            |node| node.node.clone(),
                        );
                }
                PipSource::Iteration { item, .. } if path.starts_with(&item.iteration_path) => {
                    *target = item
                        .display_nodes(path, [(described.id.as_str(), described.kind.as_str())])
                        .remove(0);
                }
                PipSource::Call { path: scope, nodes } if path == scope => {
                    *target = nodes
                        .iter()
                        .find(|node| node.id == described.id)
                        .cloned()
                        .unwrap_or_else(|| {
                            NodeObservation::pending(&described.id, &described.kind)
                        });
                }
                _ => {}
            }
        }
        Some(nodes)
    }
}

fn visible_pip_node(layout: &GraphLayout, path: &[String], id: &str) -> Option<usize> {
    let mut full = path.to_vec();
    full.push(id.to_owned());
    while let Some(id) = full.pop() {
        if let Some(display) = layout.display_index_for_scoped_node(&full, &id) {
            return Some(display);
        }
    }
    None
}

fn cover_pip_ancestors(
    layout: &GraphLayout,
    description: &WorkflowDescription,
    definition: &[String],
    runtime: &[ScopePathEntry],
    covered: &mut BTreeSet<usize>,
) {
    let mut path = definition.to_vec();
    for entry in runtime {
        if let Some(display) = layout.display_index_for_scoped_node(&path, entry.node_id()) {
            covered.insert(display);
        }
        // Beyond a Flow jump, static definitions can also have independent callers.
        if entry.is_flow() {
            break;
        }
        let Ok(next) = description.scope_definition_path_from(&path, std::slice::from_ref(entry))
        else {
            break;
        };
        path = next;
    }
}

fn iteration_runtime_path(
    item: &IterationItemObservation,
    observed: &IterationNodeObservation,
) -> Vec<ScopePathEntry> {
    if observed.runtime_path.is_empty() {
        observed.path[item.iteration_path.len()..]
            .iter()
            .map(|id| ScopePathEntry::Call {
                call_id: id.clone(),
            })
            .collect()
    } else {
        observed.runtime_path.clone()
    }
}

fn format_scope_segment(id: &str) -> String {
    if let Some((owner, binding)) = ScopePathEntry::split_binding_key(id) {
        if binding == "body" {
            display_text(&owner).replace('\n', " ")
        } else {
            display_text(&binding).replace('\n', " ")
        }
    } else {
        display_text(id).replace('\n', " ")
    }
}

fn iteration_pip_scope_label(parent_path: &[ScopePathEntry], runtime: &[ScopePathEntry]) -> String {
    let mut parts = Vec::new();
    for entry in parent_path.iter().chain(runtime.iter()) {
        match entry {
            ScopePathEntry::Flow {
                call_id,
                definition,
            } => parts.push(format!(
                "{} → {}",
                display_text(call_id).replace('\n', " "),
                display_text(&definition.path.join(" / ")).replace('\n', " ")
            )),
            ScopePathEntry::Call { call_id } => {
                if let Some((_, binding)) = ScopePathEntry::split_binding_key(call_id)
                    && binding != "body"
                {
                    parts.push(display_text(&binding).replace('\n', " "));
                }
            }
            ScopePathEntry::Loop { .. } => {}
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" · {}", parts.join(" → "))
    }
}

fn runtime_scope_owner(entry: &ScopePathEntry) -> String {
    if entry.is_flow() {
        entry.node_id().to_owned()
    } else {
        ScopePathEntry::binding_owner(entry.node_id()).unwrap_or_else(|| entry.node_id().to_owned())
    }
}

fn execution_pips<'a>(
    layout: &GraphLayout,
    observations: &[NodeObservation],
    description: &WorkflowDescription,
    snapshot: &'a StateSnapshot,
) -> Vec<ExecutionPip<'a>> {
    let active: Vec<_> = snapshot
        .iterations
        .items
        .iter()
        .filter(|item| !item.closed && !item.interrupted && item.outcome.is_none())
        .flat_map(|item| {
            item.nodes
                .iter()
                .filter(|node| node.node.status == NodeStatus::Running)
                .map(move |node| (item, node, iteration_runtime_path(item, node)))
        })
        .collect();
    // Definition paths can jump across the graph. Only runtime ancestry identifies
    // which running invokers are replaced by a deeper PiP in the same invocation.
    let ancestors: BTreeSet<_> = active
        .iter()
        .flat_map(|(item, _, runtime)| {
            runtime.iter().enumerate().map(move |(depth, entry)| {
                (
                    item.identity.clone(),
                    runtime[..depth].to_vec(),
                    runtime_scope_owner(entry),
                )
            })
        })
        .collect();
    let mut covered = BTreeSet::new();
    let mut views = Vec::new();
    let mut seen = BTreeSet::new();
    let mut call_ancestors = BTreeSet::new();
    for (item, observed, runtime) in &active {
        if ancestors.contains(&(
            item.identity.clone(),
            runtime.clone(),
            observed.node.id.clone(),
        )) {
            continue;
        }
        cover_pip_ancestors(layout, description, &[], &item.parent_path, &mut covered);
        let (owner, parent) = item
            .iteration_path
            .split_last()
            .expect("iteration has an owner");
        let static_parent = !item.parent_path.iter().any(ScopePathEntry::is_flow);
        if static_parent {
            if let Some(display) = layout.display_index_for_scoped_node(parent, owner) {
                covered.insert(display);
            }
            cover_pip_ancestors(
                layout,
                description,
                &item.iteration_path,
                runtime,
                &mut covered,
            );
        }
        for (depth, entry) in item.parent_path.iter().enumerate() {
            call_ancestors.insert((
                item.parent_stream_invocation,
                item.parent_path[..depth].to_vec(),
                runtime_scope_owner(entry),
            ));
        }
        call_ancestors.insert((
            item.parent_stream_invocation,
            item.parent_path.clone(),
            ScopePathEntry::binding_owner(owner).unwrap_or_else(|| owner.clone()),
        ));
        if let Some(display) = visible_pip_node(layout, &observed.path, &observed.node.id) {
            if static_parent && !runtime.iter().any(ScopePathEntry::is_flow) {
                covered.insert(display);
            }
            if seen.insert((item.identity.clone(), runtime.clone(), display)) {
                views.push(ExecutionPip {
                    key: PipKey::Iteration(
                        item.identity.clone(),
                        runtime.clone(),
                        observed.node.id.clone(),
                    ),
                    display,
                    title: format!(
                        "{} · item {} · call {}{}",
                        display_text(&observed.node.id).replace('\n', " "),
                        item.identity.index.get(),
                        item.identity.invocation.get(),
                        iteration_pip_scope_label(&item.parent_path, runtime),
                    ),
                    source: PipSource::Iteration { item, observed },
                });
            }
        }
    }
    let calls: Vec<_> = snapshot
        .loop_passes
        .iter()
        .filter(|pass| !pass.interrupted && pass.outcome.is_none())
        .filter(|pass| pass.path.iter().any(ScopePathEntry::is_flow))
        .filter_map(|pass| {
            let path = description.scope_definition_path(&pass.path).ok()?;
            let body = description.body(&path)?;
            let kinds: BTreeMap<_, _> = body
                .nodes
                .iter()
                .map(|node| (node.id.as_str(), node.kind.as_str()))
                .collect();
            let nodes = pass.display_nodes(
                body.execution_order
                    .iter()
                    .map(|id| (id.as_str(), kinds[id.as_str()])),
            );
            nodes
                .iter()
                .any(|node| node.status == NodeStatus::Running)
                .then_some((pass, path, Arc::<[NodeObservation]>::from(nodes)))
        })
        .collect();
    for (pass, _, _) in &calls {
        for (depth, entry) in pass.path.iter().enumerate() {
            call_ancestors.insert((
                pass.stream_invocation,
                pass.path[..depth].to_vec(),
                runtime_scope_owner(entry),
            ));
        }
    }
    for (pass, path, nodes) in calls {
        for node in nodes
            .iter()
            .filter(|node| node.status == NodeStatus::Running)
        {
            if call_ancestors.contains(&(
                pass.stream_invocation,
                pass.path.clone(),
                node.id.clone(),
            )) {
                continue;
            }
            if let Some(display) = visible_pip_node(layout, &path, &node.id) {
                cover_pip_ancestors(layout, description, &[], &pass.path, &mut covered);
                let title = pass
                    .path
                    .iter()
                    .map(|entry| match entry {
                        ScopePathEntry::Flow {
                            call_id,
                            definition,
                        } => format!(
                            "{} → {}",
                            display_text(call_id).replace('\n', " "),
                            display_text(&definition.path.join(" / ")).replace('\n', " ")
                        ),
                        _ => format_scope_segment(entry.node_id()),
                    })
                    .chain(std::iter::once(display_text(&node.id).replace('\n', " ")))
                    .collect::<Vec<_>>()
                    .join(" / ");
                views.push(ExecutionPip {
                    key: PipKey::Call(pass.stream_invocation, pass.path.clone(), node.id.clone()),
                    display,
                    title,
                    source: PipSource::Call {
                        path: path.clone(),
                        nodes: nodes.clone(),
                    },
                });
            }
        }
    }
    for display in running_display_nodes(layout, observations) {
        if covered.contains(&display) {
            continue;
        }
        let node = &layout.nodes()[display];
        let title = layout
            .node_path(display)
            .iter()
            .map(|id| format_scope_segment(id))
            .chain(std::iter::once(display_text(&node.id).replace('\n', " ")))
            .collect::<Vec<_>>()
            .join(" / ");
        views.push(ExecutionPip {
            key: PipKey::Static(layout.node_path(display).to_vec(), node.id.clone()),
            display,
            title,
            source: PipSource::Static,
        });
    }
    views
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn draw<B: Backend>(
    terminal: &mut Terminal<B>,
    root_layout: &GraphLayout,
    pip_layout: &GraphLayout,
    description: &WorkflowDescription,
    snapshot: &StateSnapshot,
    capture: &CaptureView,
    elapsed: Duration,
    view_state: &mut ViewState,
    receiver: &ObservationReader,
    status: Option<ExitStatus>,
    presentation: Presentation,
) -> Result<(), B::Error> {
    terminal.draw(|frame| {
        render_frame(
            frame,
            frame.area(),
            root_layout,
            pip_layout,
            description,
            snapshot,
            capture,
            elapsed,
            view_state,
            receiver,
            status,
            presentation,
        );
    })?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn render_frame(
    frame: &mut Frame<'_>,
    area: Rect,
    root_layout: &GraphLayout,
    pip_layout: &GraphLayout,
    description: &WorkflowDescription,
    snapshot: &StateSnapshot,
    capture: &CaptureView,
    elapsed: Duration,
    view_state: &mut ViewState,
    receiver: &ObservationReader,
    status: Option<ExitStatus>,
    presentation: Presentation,
) {
    if view_state.traces.visible {
        view_state.pips.get_mut().clear();
        let traces = receiver.trace_snapshot();
        let logs = receiver.log_snapshot();
        view_state.traces.draw(
            frame,
            &TraceViewSnapshot {
                traces: &traces,
                logs: &logs,
                data: &receiver.data_snapshot(),
                spans: snapshot.traces,
                finished: status.is_some(),
            },
        );
        if let Some(notice) = &view_state.copy_notice
            && area.height > 0
            && area.width > 0
        {
            let badge = format!(" {notice} ");
            let width = (badge.chars().count() as u16).min(area.width);
            let rect = Rect::new(area.right().saturating_sub(width), area.y, width, 1);
            frame.render_widget(
                Paragraph::new(badge).style(
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                rect,
            );
        }
        draw_help(frame, view_state);
        return;
    }
    let layout = root_layout;
    view_state.follow_latest(snapshot, layout);
    let pass = view_state.pass(snapshot);
    let static_body = is_static_body(description, &view_state.path);
    let iteration = iteration_for_scope(
        snapshot,
        &view_state.path,
        &view_state.history_offsets(),
        &view_state.iteration_items,
    );
    let display_nodes = inline_observations_with_items(
        layout,
        description,
        snapshot,
        &view_state.history_offsets(),
        &view_state.iteration_items,
    );
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(2),
    ])
    .areas(area);
    let phase = status.map_or_else(
        || "Running".to_owned(),
        |status| format!("Exited: {}", exit_code(status)),
    );
    let workflow = snapshot
        .workflow_outcome
        .map_or("Unknown", |outcome| match outcome {
            mf_telemetry::event::Outcome::Succeeded => "Succeeded",
            mf_telemetry::event::Outcome::Failed => "Failed",
        });
    let scope = if view_state.path.is_empty() {
        "root".to_owned()
    } else {
        format!("{:?}", view_state.path)
    };
    let pass_label = if let Some(item) = iteration {
        format!(
            "  |  Item: {}  |  Iteration invocation: {}",
            item.identity.index.get(),
            item.identity.invocation.get()
        )
    } else if static_body {
        "  |  No retained iteration item records".into()
    } else {
        pass.map_or(String::new(), |pass| {
            let index = pass.path.last().map_or(0, |entry| entry.index().get());
            let scope_label = if pass
                .path
                .last()
                .is_some_and(mf_telemetry::event::LoopPathEntry::is_call)
            {
                "Call".to_owned()
            } else {
                format!("Pass: {index}")
            };
            match pass.stream_invocation {
                Some(owner) => format!("  |  Invocation: {owner}  |  {scope_label}"),
                None => format!("  |  {scope_label}"),
            }
        })
    };
    frame.render_widget(Paragraph::new(match presentation {
            Presentation::Live => format!(
                "{}  |  Workflow: {workflow}  |  Process: {phase}  |  Scope: {scope}{pass_label}  |  {:.1}s",
                connection_summary(layout), elapsed.as_secs_f64()
            ),
            Presentation::Preview => format!(
                "Preview  |  Scope: {scope}{pass_label}  |  {} nodes  |  {}",
                layout.nodes().len(), connection_summary(layout)
            ),
        }), header);
    let (graph, details) = if view_state.details_visible {
        let [graph, details] =
            Layout::horizontal([Constraint::Percentage(70), Constraint::Percentage(30)])
                .areas(body);
        (graph, Some(details))
    } else {
        (body, None)
    };
    let graph = if view_state.graph_notice.is_some() || layout.unresolved_count() > 0 {
        let [warning, graph] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(graph);
        frame.render_widget(
            Paragraph::new(
                view_state
                    .graph_notice
                    .clone()
                    .unwrap_or_else(|| routing_warning(layout)),
            )
            .style(Style::default().fg(Color::Yellow)),
            warning,
        );
        graph
    } else {
        graph
    };
    view_state.reveal(layout, graph);
    view_state.mouse_graph = graph;
    let elapsed_ns = elapsed.as_nanos().min(u64::MAX as u128) as u64;
    let graph_view = GraphView::new(layout)
        .reader(receiver)
        .selected(view_state.selected)
        .offset(view_state.offset.0, view_state.offset.1)
        .elapsed_ns(elapsed_ns)
        .minimap(!view_state.minimap_hidden)
        .nodes(&display_nodes);
    let minimap_area = graph_view.minimap_area(graph);
    frame.render_widget(graph_view, graph);
    let observations = display_nodes.as_slice();
    view_state.mouse_overlays = if presentation == Presentation::Live {
        let pip_nodes = inline_observations_with_items(
            pip_layout,
            description,
            snapshot,
            &view_state.history_offsets(),
            &view_state.iteration_items,
        );
        let pip_views = execution_pips(pip_layout, &pip_nodes, description, snapshot);
        view_state.pips.get_mut().draw(
            frame,
            graph,
            PipSurface::Graph,
            PipScene {
                layout: pip_layout,
                nodes: &pip_nodes,
                reader: receiver,
                elapsed_ns,
            },
            &pip_views,
            Instant::now(),
        )
    } else {
        view_state.pips.get_mut().clear();
        Vec::new()
    };
    view_state.mouse_overlays.extend(minimap_area);
    if let Some(details) = details {
        view_state.details_height = usize::from(details.height.saturating_sub(2));
        let selected = view_state.selected;
        let collapsed_cluster = layout.is_collapsed_cluster(selected);
        let selected_node = (!collapsed_cluster)
            .then(|| {
                layout
                    .sources(selected)
                    .first()
                    .and_then(|source| observations.get(*source))
            })
            .flatten();
        let cluster = layout.cluster_of(selected).map(|cluster| {
            let cluster = &layout.clusters()[cluster];
            if collapsed_cluster {
                collapsed_cluster_details(cluster, layout.sources(selected), observations)
            } else {
                format!(
                    "Cluster: {}\n{}\nMembers: {}\n",
                    display_text(&cluster.label),
                    display_text(&cluster.annotation),
                    cluster.members.len()
                )
            }
        });
        let mut bindings = binding_details(description, &view_state.path, selected_node);
        bindings.push_str(&flow_invocation_details(
            description,
            snapshot,
            &view_state.path,
            selected_node,
            pass,
            iteration,
        ));
        if let Some(node) = selected_node.filter(|node| node.kind == "builtin.llm") {
            bindings.push_str(&crate::performance::details(
                &crate::performance::node_calls(receiver, node),
            ));
        }
        let details_body = format!(
            "{}\n{}\n{}\n{}",
            view_state.graph_notice.as_deref().unwrap_or_default(),
            cluster.unwrap_or_default(),
            details_text(selected_node, pass, snapshot, capture, &bindings),
            layout.routing_details(selected)
        );
        let (window, offset) = details_window(
            &details_body,
            usize::from(details.width.saturating_sub(2)),
            usize::from(details.height.saturating_sub(2)),
            view_state.details_offset,
        );
        view_state.details_offset = offset;
        frame.render_widget(
            Paragraph::new(window).block(
                Block::default()
                    .title("Details · d hide")
                    .title_bottom("PgUp/PgDn scroll")
                    .borders(Borders::ALL),
            ),
            details,
        );
    }
    let lifecycle = &snapshot.lifecycle;
    let controls = match presentation {
        Presentation::Preview => "q close",
        Presentation::Live if status.is_some() => "q/Enter close",
        Presentation::Live => "Ctrl-C interrupt",
    };
    let observation_line = match presentation {
        Presentation::Live => format!(
            "Delivery: {:?} | gaps: {} | drops: {} | errors: {} | traces: {}",
            lifecycle.completeness,
            lifecycle.known_missing_count,
            lifecycle.local_drops,
            snapshot.observation.errors
                + snapshot.observation.protocol_conflicts
                + lifecycle.protocol_conflicts,
            snapshot.traces.observed_spans,
        ),
        // A preview receives nothing, so reporting delivery or loss counts would
        // present unobserved state as fact.
        Presentation::Preview => "Description: static | no execution observed".to_owned(),
    };
    let footer_hint = if let Some(notice) = &view_state.copy_notice {
        format!(
            "{notice} | Arrows/wheel pan | Tab/click select | m minimap | d details | ? help | {controls}"
        )
    } else {
        format!("Arrows/wheel pan | Tab/click select | m minimap | d details | ? help | {controls}")
    };
    frame.render_widget(
        Paragraph::new(format!("{observation_line}\n{footer_hint}")),
        footer,
    );
    draw_help(frame, view_state);
}

fn draw_help(frame: &mut Frame<'_>, state: &ViewState) {
    if !state.help_visible {
        return;
    }
    let text = if state.traces.visible {
        "Up/Down, j/k   Select entry\nTab            Switch pane\n\
         g              Spans / session logs\nl              Focus related records\n\
         Home           First entry\nEnd, f         Follow latest entry\n\
         PgUp/PgDn      Scroll / page records\nv, Esc         Return to graph\n\
         Ctrl-C         Interrupt / close"
    } else {
        "Arrows / wheel Pan graph (wheel over canvas only)\nLeft click     Select node\nTab / Shift-Tab, j/k   Select node\n\
         d              Show / hide details\nPgUp/PgDn      Scroll visible details\n\
         e              Cycle connection view\nc              Cycle body view / toggle cluster\nv              Open OTEL tracing\n\
         l              Expand selected body inline\nh              Collapse body / enclosing body\n\
         Esc            Close details / collapse body\n\
         [ / ]          Older / newer pass or item\nf              Reset viewport\n\
         m              Show / hide minimap\nCtrl-C         Interrupt / close\nq, Enter       Close after completion"
    };
    let [_, horizontal, _] = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(58),
        Constraint::Fill(1),
    ])
    .areas(frame.area());
    let [_, popup, _] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(text.lines().count() as u16 + 2),
        Constraint::Fill(1),
    ])
    .areas(horizontal);
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(text).block(
            Block::default()
                .title("Shortcuts")
                .title_bottom("? / Esc close")
                .borders(Borders::ALL),
        ),
        popup,
    );
}

/// The static graph retains definitions under producers. Runtime follow stops at
/// the first dynamic invoker instead of jumping selection to its producer's body.
fn runtime_static_owner_path(path: &[mf_telemetry::event::ScopePathEntry]) -> Vec<String> {
    let mut projected = Vec::new();
    for entry in path {
        projected.push(entry.node_id().to_owned());
        if entry.is_flow() {
            break;
        }
    }
    projected
}

fn scope_pass<'a>(
    snapshot: &'a StateSnapshot,
    path: &[String],
    offsets: &BTreeMap<Vec<String>, usize>,
) -> Option<&'a LoopPassObservation> {
    let matching = scope_passes(snapshot, path, offsets);
    let offset = offsets
        .get(path)
        .copied()
        .unwrap_or_default()
        .min(matching.len().checked_sub(1)?);
    matching.get(matching.len() - offset - 1).copied()
}

fn scope_passes<'a>(
    snapshot: &'a StateSnapshot,
    path: &[String],
    offsets: &BTreeMap<Vec<String>, usize>,
) -> Vec<&'a LoopPassObservation> {
    if path.is_empty() {
        return Vec::new();
    }
    let parent = if path.len() > 1 {
        let Some(parent) = scope_pass(snapshot, &path[..path.len() - 1], offsets) else {
            return Vec::new();
        };
        Some(parent)
    } else {
        None
    };
    snapshot
        .loop_passes
        .iter()
        .filter(|pass| {
            !pass
                .path
                .iter()
                .any(mf_telemetry::event::ScopePathEntry::is_flow)
                && pass
                    .path
                    .iter()
                    .map(|entry| entry.node_id())
                    .eq(path.iter())
                && parent.is_none_or(|parent| {
                    pass.path.starts_with(&parent.path)
                        && (pass.stream_invocation == parent.stream_invocation
                            || snapshot.stream.as_ref().is_some_and(|stream| {
                                stream.invocations.iter().any(|invocation| {
                                    Some(invocation.identity.invocation) == pass.stream_invocation
                                        && invocation.identity.parent == parent.stream_invocation
                                })
                            }))
                })
        })
        .collect()
}

fn is_static_body(description: &WorkflowDescription, path: &[String]) -> bool {
    (1..=path.len()).any(|depth| {
        let scope = &path[..depth];
        description
            .body(scope)
            .is_some_and(|body| body.source.is_some() && body.state_outputs.is_empty())
    })
}

fn iteration_scope_items<'a>(
    snapshot: &'a StateSnapshot,
    path: &[String],
    offsets: &BTreeMap<Vec<String>, usize>,
) -> Vec<&'a IterationItemObservation> {
    let depth = snapshot
        .iterations
        .items
        .iter()
        .filter(|item| path.starts_with(&item.iteration_path))
        .map(|item| item.iteration_path.len())
        .max()
        .unwrap_or(0);
    snapshot
        .iterations
        .items
        .iter()
        .filter(|item| {
            if item
                .parent_path
                .iter()
                .any(mf_telemetry::event::ScopePathEntry::is_flow)
                || item.iteration_path.len() != depth
                || !path.starts_with(&item.iteration_path)
            {
                return false;
            }
            let parent = &item.iteration_path[..item.iteration_path.len() - 1];
            parent.is_empty()
                || scope_pass(snapshot, parent, offsets).is_none_or(|pass| {
                    item.parent_path == pass.path
                        && item.parent_stream_invocation == pass.stream_invocation
                })
        })
        .collect()
}

fn iteration_for_scope<'a>(
    snapshot: &'a StateSnapshot,
    path: &[String],
    offsets: &BTreeMap<Vec<String>, usize>,
    selected: &BTreeMap<Vec<String>, ItemIdentity>,
) -> Option<&'a IterationItemObservation> {
    let items = iteration_scope_items(snapshot, path, offsets);
    let owner = &items.first()?.iteration_path;
    selected
        .get(owner)
        .and_then(|id| items.iter().find(|item| &item.identity == id).copied())
        .or_else(|| {
            let offset = offsets
                .get(owner)
                .copied()
                .unwrap_or(0)
                .min(items.len() - 1);
            items.get(items.len() - offset - 1).copied()
        })
}

fn inline_observations(
    layout: &GraphLayout,
    description: &WorkflowDescription,
    snapshot: &StateSnapshot,
    offsets: &BTreeMap<Vec<String>, usize>,
) -> Vec<NodeObservation> {
    inline_observations_with_items(layout, description, snapshot, offsets, &BTreeMap::new())
}

fn inline_observations_with_items(
    layout: &GraphLayout,
    description: &WorkflowDescription,
    snapshot: &StateSnapshot,
    offsets: &BTreeMap<Vec<String>, usize>,
    selected: &BTreeMap<Vec<String>, ItemIdentity>,
) -> Vec<NodeObservation> {
    let mut scopes: BTreeMap<&[String], Vec<usize>> = BTreeMap::new();
    for source in 0..layout.all_nodes().len() {
        scopes
            .entry(layout.source_path(source))
            .or_default()
            .push(source);
    }
    let mut nodes: Vec<_> = layout
        .all_nodes()
        .iter()
        .map(|node| NodeObservation::pending(&node.id, &node.kind))
        .collect();
    for (path, sources) in scopes {
        let source_by_id: BTreeMap<_, _> = sources
            .iter()
            .map(|source| (layout.all_nodes()[*source].id.as_str(), *source))
            .collect();
        if path.is_empty() {
            for observed in &snapshot.nodes {
                if let Some(source) = source_by_id.get(observed.id.as_str()) {
                    nodes[*source] = observed.clone();
                }
            }
            continue;
        }
        let body = description
            .body(path)
            .expect("visible scope has a described body");
        let order = || {
            body.execution_order.iter().map(|id| {
                let source = source_by_id[id.as_str()];
                let node = &layout.all_nodes()[source];
                (node.id.as_str(), node.kind.as_str())
            })
        };
        let static_body = is_static_body(description, path);
        let observed = if static_body
            && let Some(item) = iteration_for_scope(snapshot, path, offsets, selected)
        {
            item.display_nodes(path, order())
        } else if !static_body && let Some(pass) = scope_pass(snapshot, path, offsets) {
            pass.display_nodes(order())
        } else {
            order()
                .map(|(id, kind)| {
                    let mut node = NodeObservation::pending(id, kind);
                    if static_body {
                        node.status = NodeStatus::Unknown;
                    }
                    node
                })
                .collect()
        };
        for observed in observed {
            let source = source_by_id[observed.id.as_str()];
            nodes[source] = observed;
        }
    }
    nodes
}

fn connection_summary(layout: &GraphLayout) -> String {
    let label = layout.connection_view().label();
    let hidden = layout.hidden_data_count();
    let mut summary = if hidden > 0 {
        format!("{label}: {hidden} data mappings hidden")
    } else {
        format!("Connections: {label}")
    };
    let transitive = layout.hidden_transitive_count();
    if transitive > 0 {
        summary.push_str(&format!(" | {transitive} transitive dependencies hidden"));
    }
    let collapsed = layout
        .clusters()
        .iter()
        .filter(|cluster| cluster.collapsed)
        .count();
    if collapsed > 0 {
        summary.push_str(&format!(
            " | {collapsed}/{} clusters collapsed | {} internal edges hidden",
            layout.clusters().len(),
            layout.hidden_cluster_edge_count()
        ));
    }
    summary
}

fn display_text(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\t' => text.push_str("    "),
            ch if ch.is_control() && ch != '\n' => text.push(' '),
            ch => text.push(ch),
        }
    }
    text
}

fn collapsed_cluster_details(
    cluster: &GraphCluster,
    members: &[usize],
    observations: &[NodeObservation],
) -> String {
    let mut text = format!(
        "Cluster: {}\n{}\nMembers:\n",
        display_text(&cluster.label),
        display_text(&cluster.annotation)
    );
    for member in members {
        let (id, status) = observations.get(*member).map_or_else(
            || ("?", crate::state::NodeStatus::Pending),
            |observation| (observation.id.as_str(), observation.status),
        );
        text.push_str(&format!("  {id}: {status:?}\n"));
    }
    text
}

/// Dynamic bodies are shown at their actual runtime owner, not drawn again as
/// synthetic static children. Full scope entries retain distinct target history.
fn flow_invocation_details(
    description: &WorkflowDescription,
    snapshot: &StateSnapshot,
    static_path: &[String],
    selected: Option<&crate::state::NodeObservation>,
    parent: Option<&LoopPassObservation>,
    item: Option<&IterationItemObservation>,
) -> String {
    use mf_telemetry::event::ScopePathEntry;
    let Some(selected) = selected else {
        return String::new();
    };
    let mut text = String::new();
    let parent_path = parent.map_or(&[][..], |pass| pass.path.as_slice());
    if description
        .scope_definition_path(parent_path)
        .ok()
        .as_deref()
        == Some(static_path)
    {
        for invocation in &snapshot.loop_passes {
            let Some(ScopePathEntry::Flow {
                call_id,
                definition,
            }) = invocation.path.get(parent_path.len())
            else {
                continue;
            };
            if invocation.path.len() != parent_path.len() + 1
                || !invocation.path.starts_with(parent_path)
                || call_id != &selected.id
            {
                continue;
            }
            text.push_str(&format!("\nFlow invocation: {}\nTarget definition: {}\nOrigin workflow: {}\nOutcome: {:?}\n",
                display_text(call_id), display_text(&definition.path.join(" / ")), definition.workflow_id, invocation.outcome));
            for body_pass in snapshot
                .loop_passes
                .iter()
                .filter(|pass| pass.path.starts_with(&invocation.path))
            {
                let Ok(path) = description.scope_definition_path(&body_pass.path) else {
                    continue;
                };
                let Some(body) = description.body(&path) else {
                    continue;
                };
                text.push_str(&format!("Body: {}\n", display_text(&path.join(" / "))));
                let kinds: BTreeMap<_, _> = body
                    .nodes
                    .iter()
                    .map(|node| (node.id.as_str(), node.kind.as_str()))
                    .collect();
                let nodes = body_pass.display_nodes(
                    body.execution_order
                        .iter()
                        .map(|id| (id.as_str(), kinds[id.as_str()])),
                );
                for node in nodes.iter().take(32) {
                    text.push_str(&format!(
                        "  {} · {} · {:?}\n",
                        display_text(&node.id),
                        display_text(&node.kind),
                        node.status
                    ));
                    if let Some(failure) = &node.failure {
                        text.push_str(&format!(
                            "    Failure: {}\n",
                            display_text(&failure.message)
                        ));
                    }
                }
                if nodes.len() > 32 {
                    text.push_str(&format!("  {} more body nodes\n", nodes.len() - 32));
                }
            }
            for item in snapshot
                .iterations
                .items
                .iter()
                .filter(|item| item.parent_path.starts_with(&invocation.path))
            {
                text.push_str(&format!(
                    "Iteration item: {}:{} ({:?})\n",
                    item.identity.invocation.get(),
                    item.identity.index.get(),
                    item.outcome
                ));
                for node in item.nodes.iter().take(32) {
                    text.push_str(&format!(
                        "  {} / {} · {:?}\n",
                        display_text(&node.path.join(" / ")),
                        display_text(&node.node.id),
                        node.node.status
                    ));
                }
                if item.nodes.len() > 32 {
                    text.push_str(&format!("  {} more item nodes\n", item.nodes.len() - 32));
                }
            }
        }
    }
    if let Some(item) = item {
        let mut targets = BTreeSet::new();
        for node in &item.nodes {
            let Some((
                index,
                ScopePathEntry::Flow {
                    call_id,
                    definition,
                },
            )) = node
                .runtime_path
                .iter()
                .enumerate()
                .find(|(_, entry)| entry.is_flow())
            else {
                continue;
            };
            let mut owner = item.iteration_path.clone();
            owner.extend(
                node.runtime_path[..index]
                    .iter()
                    .map(|entry| entry.node_id().to_owned()),
            );
            if owner != static_path || call_id != &selected.id {
                continue;
            }
            let target = node.runtime_path[..=index].to_vec();
            if targets.insert(target) {
                text.push_str(&format!(
                    "\nFlow invocation in item {}:{}\nTarget definition: {}\nOrigin workflow: {}\n",
                    item.identity.invocation.get(),
                    item.identity.index.get(),
                    display_text(&definition.path.join(" / ")),
                    definition.workflow_id
                ));
            }
            text.push_str(&format!(
                "  {} / {} · {:?}\n",
                display_text(&node.path.join(" / ")),
                display_text(&node.node.id),
                node.node.status
            ));
        }
    }
    text
}

fn binding_details(
    description: &WorkflowDescription,
    path: &[String],
    node: Option<&NodeObservation>,
) -> String {
    let Some(node) = node else {
        return String::new();
    };
    let (data, controls, orders) = if path.is_empty() {
        (
            &description.data_edges,
            &description.control_edges,
            &description.order_edges,
        )
    } else if let Some(body) = description.body(path) {
        (&body.data_edges, &body.control_edges, &body.order_edges)
    } else {
        return String::new();
    };
    let label = |value: &str| value.escape_debug().to_string();
    let mut inputs: BTreeMap<(&str, bool), Vec<_>> = BTreeMap::new();
    for edge in data.iter().filter(|edge| edge.to_node == node.id) {
        inputs
            .entry((&edge.to_input, edge.exclusive))
            .or_default()
            .push(edge);
    }
    let mut text = String::from("Input bindings:\n");
    if inputs.is_empty() {
        text.push_str("  none\n");
    }
    for ((input, exclusive), mut sources) in inputs {
        sources.sort_by_key(|edge| (&edge.from_node, &edge.from_output));
        text.push_str(&format!(
            "  {}{}\n",
            label(input),
            if exclusive { " [exclusive]" } else { "" }
        ));
        let all_skipped = !node.possibly_missing_events
            && !node.conflicted
            && sources.iter().all(|edge| {
                node.skip_causes.iter().any(|cause| {
                    cause.source_node() == edge.from_node
                        && cause.source_output() == Some(edge.from_output.as_str())
                })
            });
        for edge in sources {
            text.push_str(&format!(
                "    {}.{}\n",
                label(&edge.from_node),
                label(&edge.from_output)
            ));
        }
        if exclusive {
            let selected = (!node.possibly_missing_events && !node.conflicted)
                .then(|| {
                    node.input_selections
                        .iter()
                        .find(|selection| selection.input == input)
                })
                .flatten();
            if let Some(selected) = selected {
                text.push_str(&format!(
                    "    selected: {}.{}\n",
                    label(&selected.source_node),
                    label(&selected.source_output)
                ));
            } else if all_skipped {
                text.push_str("    selected: none (all candidates skipped)\n");
            } else {
                text.push_str("    selected: unknown\n");
            }
        }
    }
    let mut prerequisites = Vec::new();
    for edge in controls.iter().filter(|edge| edge.to_node == node.id) {
        prerequisites.push(format!(
            "  output {}.{}",
            label(&edge.from_node),
            label(&edge.from_output)
        ));
    }
    for edge in orders.iter().filter(|edge| edge.to_node == node.id) {
        prerequisites.push(format!("  success of {}", label(&edge.from_node)));
    }
    prerequisites.sort();
    text.push_str("Execution prerequisites:\n");
    if prerequisites.is_empty() {
        text.push_str("  none\n");
    } else {
        text.push_str(&prerequisites.join("\n"));
        text.push('\n');
    }
    let mut outgoing = Vec::new();
    for edge in data.iter().filter(|edge| edge.from_node == node.id) {
        outgoing.push(format!(
            "  {} -> {}.{}{}",
            label(&edge.from_output),
            label(&edge.to_node),
            label(&edge.to_input),
            if edge.exclusive { " [exclusive]" } else { "" }
        ));
    }
    for edge in controls.iter().filter(|edge| edge.from_node == node.id) {
        outgoing.push(format!(
            "  output {} -> {}",
            label(&edge.from_output),
            label(&edge.to_node)
        ));
    }
    for edge in orders.iter().filter(|edge| edge.from_node == node.id) {
        outgoing.push(format!("  success -> {}", label(&edge.to_node)));
    }
    outgoing.sort();
    text.push_str("Consumers:\n");
    if outgoing.is_empty() {
        text.push_str("  none\n");
    } else {
        text.push_str(&outgoing.join("\n"));
        text.push('\n');
    }
    if node.omitted_input_selections > 0 {
        text.push_str(&format!(
            "Omitted selection observations: {}\n",
            node.omitted_input_selections
        ));
    }
    text
}

fn details_window(text: &str, width: usize, height: usize, offset: usize) -> (String, usize) {
    if width == 0 || height == 0 {
        return (String::new(), 0);
    }
    let mut tail = std::collections::VecDeque::new();
    let mut window = Vec::new();
    let mut rows = 0;
    let mut emit = |line: String| {
        if rows >= offset && window.len() < height {
            window.push(line.clone());
        }
        if tail.len() == height {
            tail.pop_front();
        }
        tail.push_back(line);
        rows += 1;
    };
    for source in text.split('\n') {
        let span = ratatui::text::Span::raw(source);
        let mut line = String::new();
        let mut used = 0;
        for grapheme in span.styled_graphemes(Style::default()) {
            let cells = ratatui::text::Span::raw(grapheme.symbol).width();
            if cells == 0 {
                continue;
            }
            if used + cells > width && !line.is_empty() {
                emit(std::mem::take(&mut line));
                used = 0;
            }
            if cells > width {
                line.push('?');
                used += 1;
            } else {
                line.push_str(grapheme.symbol);
                used += cells;
            }
        }
        emit(line);
    }
    let clamped = offset.min(rows.saturating_sub(height));
    if clamped != offset {
        (tail.into_iter().collect::<Vec<_>>().join("\n"), clamped)
    } else {
        (window.join("\n"), offset)
    }
}

fn routing_warning(layout: &GraphLayout) -> String {
    let count = layout.unresolved_count();
    if count == 0 {
        String::new()
    } else {
        format!("Connections: {count} unresolved (see Details)")
    }
}

fn details_text(
    node: Option<&NodeObservation>,
    pass: Option<&LoopPassObservation>,
    snapshot: &StateSnapshot,
    capture: &CaptureView,
    bindings: &str,
) -> String {
    let mut details = String::new();
    details.push_str(&format!("Iteration details: {} retained items | {} missing records | {} conflicts | {} retention overflows\n", snapshot.iterations.items.len(), snapshot.iterations.known_missing_count, snapshot.iterations.protocol_conflicts, snapshot.iterations.retention_overflows));
    let parent_path = pass.map_or(&[][..], |pass| pass.path.as_slice());
    if let Some(node) = node {
        details.push_str(&format!(
            "{} ({})\nStatus: {:?}\n",
            node.id, node.kind, node.status
        ));
        details.push_str(bindings);
        if let Some(stream) = &snapshot.stream {
            if parent_path.is_empty()
                && let Some(metrics) = stream.nodes.iter().find(|metrics| metrics.id == node.id)
            {
                details.push_str(&format!(
                    "Observed calls: {}\nCompleted: {} | Results: {}\n",
                    metrics.observed_invocations,
                    metrics.observed_completions,
                    metrics.observed_results
                ));
                if let Some(count) = metrics.buffered_items {
                    details.push_str(&format!("Buffered items: {}\n", count.get()));
                }
                if let Some(reason) = &metrics.last_flush_reason {
                    details.push_str(&format!("Last flush: {reason}\n"));
                }
            }
            if let Some(invocation) = stream.invocations.iter().rev().find(|invocation| {
                invocation.node.id == node.id
                    && invocation.path == parent_path
                    && invocation.identity.parent == pass.and_then(|pass| pass.stream_invocation)
            }) {
                details.push_str(&format!(
                    "Invocation: {} ({:?})\n",
                    invocation.identity.invocation, invocation.identity.trigger
                ));
                if let Some(message) = invocation.identity.message {
                    details.push_str(&format!(
                        "Message: {}:{}\n",
                        message.domain, message.sequence
                    ));
                }
                if invocation.completed_passes > 0
                    || invocation.active_pass.is_some()
                    || invocation.loop_summary.is_some()
                {
                    details.push_str(&format!(
                        "Completed passes: {}\n",
                        invocation.completed_passes
                    ));
                    if let Some(index) = invocation.active_pass {
                        details.push_str(&format!("Active pass: {}\n", index.get()));
                    }
                    if let Some(summary) = &invocation.loop_summary {
                        details.push_str(&format!("Stop reason: {:?}\n", summary.reason));
                    }
                }
            }
            if pass.is_some_and(|pass| !pass.nodes.iter().any(|detail| detail.id == node.id)) {
                details.push_str("Node detail evicted; compact status retained\n");
            }
        }
        if let Some(duration) = node.duration_ns {
            details.push_str(&format!(
                "Duration: {}\n",
                format_duration_ns(duration.get().max(0) as u64)
            ));
        }
        if !node.produced_ports.is_empty() {
            details.push_str(&format!("Produced: {}\n", node.produced_ports.join(", ")));
        }
        if !node.skipped_ports.is_empty() {
            details.push_str(&format!("Skipped: {}\n", node.skipped_ports.join(", ")));
        }
        for cause in &node.skip_causes {
            match cause.source_output() {
                Some(port) => {
                    details.push_str(&format!("Skipped by {}.{port}\n", cause.source_node()))
                }
                None => details.push_str(&format!(
                    "Skipped by unsuccessful node {}\n",
                    cause.source_node()
                )),
            }
        }
        if node.omitted_port_names != 0 || node.omitted_skip_causes != 0 {
            details.push_str(&format!(
                "Omitted ports: {}, skip causes: {}\n",
                node.omitted_port_names, node.omitted_skip_causes
            ));
        }
        if let Some(failure) = &node.failure {
            details.push_str(&format!(
                "Failure ({:?}): {}\n",
                failure.phase, failure.message
            ));
        }
        if node.possibly_missing_events || node.conflicted {
            details.push_str("Node observation may be incomplete\n");
        }
        if snapshot.stream.as_ref().is_none_or(|stream| {
            parent_path.is_empty()
                && !stream
                    .invocations
                    .iter()
                    .any(|invocation| invocation.node.id == node.id && invocation.path.is_empty())
        }) && let Some(loop_state) = snapshot.loop_overviews.iter().find(|overview| {
            overview.parent_path == parent_path
                && mf_telemetry::event::ScopePathEntry::binding_owner(&overview.loop_id)
                    .unwrap_or_else(|| overview.loop_id.clone())
                    == node.id
        }) {
            details.push_str(&format!(
                "Completed passes: {}\n",
                loop_state.completed_passes
            ));
            if let Some(index) = loop_state.active_index {
                details.push_str(&format!("Active pass: {}\n", index.get()));
            }
            if let Some(reason) = loop_state.stop_reason {
                details.push_str(&format!("Stop reason: {reason:?}\n"));
            }
        }
    }
    if let Some(stream) = &snapshot.stream {
        if let Some(counts) = &stream.counts {
            details.push_str(&format!("Workflow totals\nStartup: {} | Messages: {}\nCompleted frames: {}\nDelivered outputs: {}\n", counts.startup_frames, counts.emitted_messages, counts.completed_frames, counts.delivered_outputs));
        }
        if let Some(failure) = &stream.failure {
            details.push_str(&format!(
                "Workflow failure ({}): {}\n",
                failure.phase, failure.message
            ));
        }
        if stream.hidden_invocations != 0 {
            details.push_str(&format!(
                "Older invocation details hidden: {}\n",
                stream.hidden_invocations
            ));
        }
        let unresolved = stream
            .invocations
            .iter()
            .filter(|invocation| invocation.node.possibly_missing_events)
            .count();
        if unresolved != 0 {
            details.push_str(&format!("Unresolved invocation outcomes: {unresolved}\n"));
        }
    }
    if snapshot.hidden_loop_passes != 0 {
        details.push_str(&format!(
            "Older pass details hidden: {}\n",
            snapshot.hidden_loop_passes
        ));
    }
    if snapshot.lifecycle.unverified_retransmissions != 0 {
        details.push_str(&format!(
            "Retransmissions outside verification coverage: {}\n",
            snapshot.lifecycle.unverified_retransmissions
        ));
    }
    if snapshot.lifecycle.final_sequence.is_none() {
        details.push_str("Final lifecycle boundary missing\n");
    }
    if let Some(failure) = &snapshot.workflow_failure {
        details.push_str(&format!(
            "Workflow failure ({:?}): {}\n",
            failure.phase, failure.message
        ));
    }
    if snapshot.observation.retention_overflows != 0 {
        details.push_str(&format!(
            "Observation retention limit reached: {}\n",
            snapshot.observation.retention_overflows
        ));
    }
    if snapshot.traces.local_drops != 0 {
        details.push_str(&format!("Trace drops: {}\n", snapshot.traces.local_drops));
    }
    if snapshot.diagnostic_bytes_dropped != 0 {
        details.push_str(&format!(
            "Observation diagnostics dropped {} bytes\n",
            snapshot.diagnostic_bytes_dropped
        ));
    }
    if capture.stderr_dropped != 0 {
        details.push_str(&format!(
            "Stderr history dropped {} bytes\n",
            capture.stderr_dropped
        ));
    }
    if let Some(error) = capture.error.as_deref() {
        details.push_str(&format!("Output incomplete: {error}\n"));
    }
    if !snapshot.diagnostics.is_empty() {
        details.push_str("Observation diagnostics:\n");
        for diagnostic in snapshot.diagnostics.iter().rev().take(3) {
            details.push_str(diagnostic);
            details.push('\n');
        }
    }
    details.push_str("Stderr tail:\n");
    details.push_str(&capture.stderr_tail);
    details
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect()
}

#[derive(Clone, Debug)]
enum SelectionAnchor {
    Node(Vec<String>, String),
    Cluster(Vec<String>, usize),
}

fn selection_anchor(layout: &GraphLayout, selected: usize) -> Option<SelectionAnchor> {
    if layout.is_collapsed_cluster(selected) {
        return layout.cluster_of(selected).map(|cluster| {
            let (path, index) = layout.cluster_key(cluster);
            SelectionAnchor::Cluster(path.clone(), *index)
        });
    }
    let source = *layout.sources(selected).first()?;
    Some(SelectionAnchor::Node(
        layout.source_path(source).to_vec(),
        layout.all_nodes().get(source)?.id.clone(),
    ))
}

fn anchor_display(layout: &GraphLayout, anchor: &SelectionAnchor) -> Option<usize> {
    match anchor {
        SelectionAnchor::Node(path, id) => layout.display_index_for_scoped_node(path, id),
        SelectionAnchor::Cluster(path, index) => {
            let cluster = layout
                .clusters()
                .iter()
                .enumerate()
                .find_map(|(cluster, _)| {
                    (layout.cluster_key(cluster).0 == *path
                        && layout.cluster_key(cluster).1 == *index)
                        .then_some(cluster)
                })?;
            layout.display_index_for_cluster(cluster).or_else(|| {
                layout.clusters()[cluster]
                    .members
                    .first()
                    .and_then(|source| layout.display_index_for_source(*source))
            })
        }
    }
}

#[derive(Clone, Default)]
struct GraphViewport {
    offset: (u32, u32),
    selected: usize,
    details_offset: usize,
}

fn default_body_states(description: &WorkflowDescription) -> BTreeMap<Vec<String>, BodyDisplay> {
    description
        .loop_bodies
        .iter()
        .map(|body| (body.path.clone(), BodyDisplay::Summary))
        .collect()
}

struct ExecutionFrame<'a> {
    reader: &'a ObservationReader,
    snapshot: &'a StateSnapshot,
    elapsed: Duration,
    phase: &'a str,
}

pub struct ObservationView {
    description: WorkflowDescription,
    root: Arc<GraphLayout>,
    execution: Arc<GraphLayout>,
    pip_layout: Arc<GraphLayout>,
    body_states: BTreeMap<Vec<String>, BodyDisplay>,
    viewports: BTreeMap<ConnectionView, GraphViewport>,
    collapsed: BTreeMap<Vec<String>, BTreeSet<usize>>,
    cluster_focus: BTreeMap<(Vec<String>, usize), String>,
    state: ViewState,
    selection: ViewportSelection,
    clipboard: Box<dyn Clipboard>,
}
impl ObservationView {
    pub fn new(description: &WorkflowDescription) -> Result<Self, RunError> {
        let body_states = default_body_states(description);
        let collapsed: BTreeMap<Vec<String>, BTreeSet<usize>> =
            std::iter::once((Vec::new(), &description.clusters))
                .chain(
                    description
                        .loop_bodies
                        .iter()
                        .map(|body| (body.path.clone(), &body.clusters)),
                )
                .map(|(path, clusters)| {
                    let folded = clusters
                        .iter()
                        .enumerate()
                        .filter_map(|(index, cluster)| cluster.collapsed.then_some(index))
                        .collect();
                    (path, folded)
                })
                .collect();
        let root = Arc::new(
            GraphLayout::with_body_states(
                description,
                ConnectionView::Execution,
                &body_states,
                &collapsed,
            )
            .context(GraphSnafu)?,
        );
        let execution = Arc::clone(&root);
        // PiPs expose individual running members even when the main graph starts folded.
        let pip_layout = if collapsed.values().all(BTreeSet::is_empty) && body_states.is_empty() {
            Arc::clone(&root)
        } else {
            Arc::new(
                GraphLayout::with_expanded_bodies(
                    description,
                    ConnectionView::Execution,
                    &description
                        .loop_bodies
                        .iter()
                        .map(|body| body.path.clone())
                        .collect(),
                    &BTreeMap::new(),
                )
                .context(GraphSnafu)?,
            )
        };
        Ok(Self {
            description: description.clone(),
            execution,
            pip_layout,
            root,
            body_states,
            viewports: BTreeMap::new(),
            collapsed,
            cluster_focus: BTreeMap::new(),
            state: ViewState::default(),
            selection: ViewportSelection::default(),
            clipboard: Box::new(SystemClipboard),
        })
    }

    fn collapse_body_path(&self) -> Option<Vec<String>> {
        if self.root.is_open_body(self.state.selected) {
            return self.selected_body();
        }
        // A summary can show a leaf without its original Router or Call owners.
        // Collapse the nearest owner that is actually displayed.
        let path = self.root.node_path(self.state.selected);
        (1..=path.len()).rev().find_map(|end| {
            let owner = self
                .root
                .display_index_for_scoped_node(&path[..end - 1], &path[end - 1])?;
            self.root.is_open_body(owner).then(|| path[..end].to_vec())
        })
    }

    fn can_collapse_body(&self) -> bool {
        self.collapse_body_path().is_some()
    }

    fn selected_body(&self) -> Option<Vec<String>> {
        if self.root.is_collapsed_cluster(self.state.selected) {
            return None;
        }
        let node = self.root.nodes().get(self.state.selected)?;
        self.description
            .body_paths_for_node(self.root.node_path(self.state.selected), &node.id)
            .first()
            .map(|path| (*path).clone())
    }

    fn set_body_state(&mut self, path: &[String], display: BodyDisplay) -> Result<(), RunError> {
        let mut states = self.body_states.clone();
        let (key, parent) = path.split_last().expect("body path is nonempty");
        // Decode the binding once; the resulting physical node ID remains opaque.
        let owner = ScopePathEntry::binding_owner(key);
        for sibling in self
            .description
            .body_paths_for_node(parent, owner.as_deref().unwrap_or(key))
        {
            if display == BodyDisplay::Hidden {
                states.remove(sibling);
            } else {
                states.insert(sibling.clone(), display);
            }
        }
        let root = GraphLayout::with_body_states(
            &self.description,
            self.root.connection_view(),
            &states,
            &self.collapsed,
        )
        .context(GraphSnafu)?;
        self.state.selected = root
            .display_index_for_scoped_node(parent, key)
            .unwrap_or_default();
        self.root = Arc::new(root);
        self.body_states = states;
        self.state.sync_scope(&self.root);
        self.state.reveal_selected = true;
        self.state.details_offset = 0;
        Ok(())
    }

    fn toggle_cluster(&mut self) -> Result<(), RunError> {
        let selected = self.state.selected;
        let Some(cluster) = self.root.cluster_of(selected) else {
            return Ok(());
        };
        let (path, index) = self.root.cluster_key(cluster).clone();
        let collapsed = self.root.clusters()[cluster].collapsed;
        let anchor = selection_anchor(&self.root, selected).expect("cluster has a selection");
        if !collapsed && let Some(source) = self.root.sources(selected).first() {
            self.cluster_focus.insert(
                (path.clone(), index),
                self.root.all_nodes()[*source].id.clone(),
            );
        }
        let mut folded = self.collapsed.clone();
        let set = folded.entry(path.clone()).or_default();
        if collapsed {
            set.remove(&index);
        } else {
            set.insert(index);
        }
        let root = Arc::new(
            GraphLayout::with_body_states(
                &self.description,
                self.root.connection_view(),
                &self.body_states,
                &folded,
            )
            .context(GraphSnafu)?,
        );
        let default_states = default_body_states(&self.description);
        let execution = if self.body_states == default_states {
            Arc::clone(&root)
        } else {
            Arc::new(
                GraphLayout::with_body_states(
                    &self.description,
                    self.root.connection_view(),
                    &default_states,
                    &folded,
                )
                .context(GraphSnafu)?,
            )
        };
        self.state.selected = if collapsed {
            self.cluster_focus
                .get(&(path.clone(), index))
                .and_then(|id| root.display_index_for_scoped_node(&path, id))
                .or_else(|| anchor_display(&root, &anchor))
        } else {
            anchor_display(&root, &anchor)
        }
        .unwrap_or_default();
        self.root = root;
        self.execution = execution;
        self.collapsed = folded;
        self.state.sync_scope(&self.root);
        self.state.reveal_selected = true;
        self.state.details_offset = 0;
        self.save_viewport();
        Ok(())
    }
    fn save_viewport(&mut self) {
        self.viewports.insert(
            self.root.connection_view(),
            GraphViewport {
                offset: self.state.offset,
                selected: self.state.selected,
                details_offset: self.state.details_offset,
            },
        );
    }
    fn restore_viewport(&mut self) {
        let viewport = self
            .viewports
            .get(&self.root.connection_view())
            .cloned()
            .unwrap_or_default();
        self.state.offset = viewport.offset;
        self.state.selected = viewport
            .selected
            .min(self.root.nodes().len().saturating_sub(1));
        self.state.details_offset = viewport.details_offset;
        self.state.reveal_selected = true;
    }
    fn switch_connections(&mut self) -> Result<(), RunError> {
        let anchor = selection_anchor(&self.root, self.state.selected);
        let root = Arc::new(
            GraphLayout::with_body_states(
                &self.description,
                self.root.connection_view().next(),
                &self.body_states,
                &self.collapsed,
            )
            .context(GraphSnafu)?,
        );
        let default_states = default_body_states(&self.description);
        let execution = if self.body_states == default_states {
            Arc::clone(&root)
        } else {
            Arc::new(
                GraphLayout::with_body_states(
                    &self.description,
                    root.connection_view(),
                    &default_states,
                    &self.collapsed,
                )
                .context(GraphSnafu)?,
            )
        };
        let pip_layout =
            if self.collapsed.values().all(BTreeSet::is_empty) && self.body_states.is_empty() {
                Arc::clone(&root)
            } else {
                Arc::new(
                    GraphLayout::with_expanded_bodies(
                        &self.description,
                        root.connection_view(),
                        &self
                            .description
                            .loop_bodies
                            .iter()
                            .map(|body| body.path.clone())
                            .collect(),
                        &BTreeMap::new(),
                    )
                    .context(GraphSnafu)?,
                )
            };
        self.save_viewport();
        self.root = root;
        self.execution = execution;
        self.pip_layout = pip_layout;
        self.restore_viewport();
        if let Some(anchor) = anchor
            && let Some(selected) = anchor_display(&self.root, &anchor)
        {
            self.state.selected = selected;
        }
        self.state.sync_scope(&self.root);
        Ok(())
    }
    fn handle_navigation(
        &mut self,
        key: KeyCode,
        snapshot: &StateSnapshot,
        traces: &TraceSnapshot,
        logs: &LogSnapshot,
    ) {
        if !self.state.traces.visible {
            let selected = self.state.selected;
            let open = || BodyDisplay::open_for(&self.root.nodes()[selected].kind);
            let result = match key {
                KeyCode::Char('c') => Some(if let Some(path) = self.selected_body() {
                    let display = match self.root.body_display(selected).unwrap_or_default() {
                        BodyDisplay::Expanded if self.root.can_summarize_body(selected) => {
                            BodyDisplay::Summary
                        }
                        BodyDisplay::Expanded | BodyDisplay::Summary => BodyDisplay::Hidden,
                        BodyDisplay::Hidden => open(),
                    };
                    self.set_body_state(&path, display)
                } else {
                    self.toggle_cluster()
                }),
                KeyCode::Char('l') => Some(if let Some(path) = self.selected_body() {
                    self.set_body_state(&path, open())
                } else {
                    Ok(())
                }),
                KeyCode::Char('h') | KeyCode::Esc
                    if !(key == KeyCode::Esc && self.state.details_visible) =>
                {
                    Some(if let Some(path) = self.collapse_body_path() {
                        self.set_body_state(&path, BodyDisplay::Hidden)
                    } else {
                        Ok(())
                    })
                }
                KeyCode::Char('e') => Some(self.switch_connections()),
                _ => None,
            };
            if let Some(result) = result {
                self.state.graph_notice = result
                    .err()
                    .map(|error| format!("Graph update unavailable: {error}"));
                return;
            }
        }
        self.state
            .handle_key(key, snapshot, &self.root, traces, logs);
    }
    pub fn handle_key(&mut self, key: KeyCode, reader: &ObservationReader) {
        if self.state.handle_help(key) {
            return;
        }
        let traces = reader.trace_snapshot();
        if !self
            .state
            .traces
            .handle_data_key(key, &traces, &reader.data_snapshot())
        {
            self.handle_navigation(
                key,
                &reader.snapshot_shared(),
                &traces,
                &reader.log_snapshot(),
            );
        }
    }
    /// Route mouse input using the last rendered inspector canvas bounds.
    pub fn handle_mouse(&mut self, event: MouseEvent) {
        match self.selection.handle_mouse(event) {
            SelectionMouseOutcome::CopyRequested => {
                self.copy_selection();
            }
            SelectionMouseOutcome::Updated => {}
            SelectionMouseOutcome::Started => {
                self.state.copy_notice = None;
                self.state.handle_mouse(event, &self.root);
            }
            SelectionMouseOutcome::Pass => {
                self.state.handle_mouse(event, &self.root);
            }
        }
    }

    pub fn handle_mouse_without_selection(&mut self, event: MouseEvent) {
        self.state.handle_mouse(event, &self.root);
    }

    pub fn copy_selection(&mut self) -> bool {
        let Some(notice) = self.selection.copy_to(self.clipboard.as_mut()) else {
            return false;
        };
        self.state.copy_notice = Some(notice);
        true
    }

    pub fn handle_copy_key(&mut self, key: &crossterm::event::KeyEvent) -> bool {
        if self.selection.has_selection() {
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('y') | KeyCode::Char('c'))
            {
                return self.copy_selection();
            }
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                && key.code == KeyCode::Char('y')
            {
                return self.copy_selection();
            }
            if key.code == KeyCode::Esc {
                self.selection.clear();
                self.state.copy_notice = None;
                return true;
            }
        }
        self.state.copy_notice = None;
        false
    }
    pub fn dismiss_overlay(&mut self) -> bool {
        if self.state.help_visible {
            self.state.help_visible = false;
            true
        } else if !self.state.traces.visible && self.state.details_visible {
            self.state.details_visible = false;
            true
        } else if !self.state.traces.visible
            && let Some(path) = self.collapse_body_path()
        {
            self.state.graph_notice = self
                .set_body_state(&path, BodyDisplay::Hidden)
                .err()
                .map(|error| format!("Graph update unavailable: {error}"));
            true
        } else {
            false
        }
    }
    pub fn hide_pips(&self) {
        self.state.pips.borrow_mut().clear();
    }

    pub fn frame_wait(&self, idle: Duration) -> Duration {
        self.state.pips.borrow().frame_wait(idle, Instant::now())
    }

    pub fn render_execution(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        observation: &LocalObservation,
    ) {
        let snapshot = observation.reader.snapshot_shared();
        let elapsed = observation.elapsed();
        let phase = match snapshot.workflow_outcome {
            Some(mf_telemetry::event::Outcome::Succeeded) => "Succeeded".to_owned(),
            Some(mf_telemetry::event::Outcome::Failed) => "Failed".to_owned(),
            None => observation.status().map_or_else(
                || "Running".to_owned(),
                |status| format!("Exited {}", exit_code(status)),
            ),
        };
        self.render_execution_snapshot(
            frame,
            area,
            ExecutionFrame {
                reader: &observation.reader,
                snapshot: &snapshot,
                elapsed,
                phase: &phase,
            },
            Instant::now(),
        );
    }
    fn render_execution_snapshot(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        execution: ExecutionFrame<'_>,
        now: Instant,
    ) {
        let ExecutionFrame {
            reader,
            snapshot,
            elapsed,
            phase,
        } = execution;
        let completed = snapshot
            .nodes
            .iter()
            .filter(|node| {
                matches!(
                    node.status,
                    NodeStatus::Succeeded | NodeStatus::Failed | NodeStatus::Skipped
                )
            })
            .count();
        // Follow default-view execution independently of the full inspector's navigation state.
        let mut state = ViewState::default();
        state.follow_latest(snapshot, &self.execution);
        let current = self
            .execution
            .nodes()
            .get(state.selected)
            .map_or("", |node| node.id.as_str());
        let [header, graph, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(u16::from(area.height > 2)),
        ])
        .areas(area);
        frame.render_widget(
            Paragraph::new(format!(
                "Flow: {phase} | {completed}/{} | {current} | {:.1}s",
                snapshot.nodes.len(),
                elapsed.as_secs_f64(),
            )),
            header,
        );
        state.reveal(&self.execution, graph);
        let nodes = inline_observations_with_items(
            &self.execution,
            &self.description,
            snapshot,
            &BTreeMap::new(),
            &state.iteration_items,
        );
        let elapsed_ns = elapsed.as_nanos().min(u64::MAX as u128) as u64;
        frame.render_widget(
            GraphView::new(&self.execution)
                .reader(reader)
                .nodes(&nodes)
                .selected(state.selected)
                .offset(state.offset.0, state.offset.1)
                .elapsed_ns(elapsed_ns),
            graph,
        );
        let pip_nodes = inline_observations(
            &self.pip_layout,
            &self.description,
            snapshot,
            &BTreeMap::new(),
        );
        let pip_views = execution_pips(&self.pip_layout, &pip_nodes, &self.description, snapshot);
        self.state.pips.borrow_mut().draw(
            frame,
            graph,
            PipSurface::ChatOverview,
            PipScene {
                layout: &self.pip_layout,
                nodes: &pip_nodes,
                reader,
                elapsed_ns,
            },
            &pip_views,
            now,
        );
        frame.render_widget(
            Paragraph::new(format!("Delivery: {:?}", snapshot.lifecycle.completeness))
                .style(Style::default().fg(Color::DarkGray)),
            footer,
        );
    }
    pub fn draw(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<Box<dyn Write>>>,
        observation: &LocalObservation,
    ) -> Result<(), RunError> {
        self.draw_observation(
            terminal,
            &observation.reader,
            &observation.capture_view(),
            observation.elapsed(),
            observation.status(),
            Presentation::Live,
        )
        .context(TerminalSnafu)
    }
    pub fn help_visible(&self) -> bool {
        self.state.help_visible
    }

    pub fn has_open_panel(&self) -> bool {
        self.can_collapse_body() || self.state.traces.visible || self.state.details_visible
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render_observation_in_area(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        reader: &ObservationReader,
        capture: &CaptureView,
        elapsed: Duration,
        status: Option<ExitStatus>,
        presentation: Presentation,
    ) {
        render_frame(
            frame,
            area,
            &self.root,
            &self.pip_layout,
            &self.description,
            &reader.snapshot_shared(),
            capture,
            elapsed,
            &mut self.state,
            reader,
            status,
            presentation,
        );
    }

    /// Render the presentation from explicit observation inputs.
    ///
    /// Live supervision and static previews differ only in where these values come
    /// from and how the header and footer label the session.
    pub fn draw_observation<B: Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
        reader: &ObservationReader,
        capture: &CaptureView,
        elapsed: Duration,
        status: Option<ExitStatus>,
        presentation: Presentation,
    ) -> Result<(), B::Error> {
        let snapshot = reader.snapshot_shared();
        terminal.draw(|frame| {
            render_frame(
                frame,
                frame.area(),
                &self.root,
                &self.pip_layout,
                &self.description,
                &snapshot,
                capture,
                elapsed,
                &mut self.state,
                reader,
                status,
                presentation,
            );
            self.selection.capture_and_highlight(frame);
        })?;
        Ok(())
    }

    #[cfg(test)]
    fn expand_all_bodies(&mut self) {
        self.body_states = self
            .description
            .loop_bodies
            .iter()
            .map(|body| (body.path.clone(), BodyDisplay::Expanded))
            .collect();
        self.root = Arc::new(
            GraphLayout::with_body_states(
                &self.description,
                self.root.connection_view(),
                &self.body_states,
                &self.collapsed,
            )
            .unwrap(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{pips::parallel_pip_areas, *};

    fn wait_for_outcome(run: &mut LocalRun) -> LocalOutcome {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(outcome) = run.poll().unwrap() {
                return outcome;
            }
            assert!(Instant::now() < deadline, "local capture did not finish");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn native_record_decoder_preserves_fragmented_utf8_and_validates_unique_keys() {
        let bytes = "{\"text\":\"é\"}\n\n{\"count\":2}".as_bytes();
        let mut decoder = NativeOutputDecoder::default();
        let mut records = Vec::new();
        for byte in bytes {
            decoder
                .feed(&[*byte], &mut |record| {
                    records.push(record);
                    Ok(())
                })
                .unwrap();
        }
        decoder
            .finish(&mut |record| {
                records.push(record);
                Ok(())
            })
            .unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["text"].as_str(), Some("é"));
        assert_eq!(records[1]["count"].as_u64(), Some(2));
        let error = NativeOutputDecoder::default()
            .feed(b"{\"x\":1,\"x\":2}\n", &mut |_| Ok(()))
            .unwrap_err();
        assert!(matches!(error, CaptureFailure::OutputRecord { .. }));
    }

    #[test]
    fn native_capture_delivers_records_before_process_completion() {
        let root = tempfile::tempdir().unwrap();
        let release = root.path().join("release");
        let mut command = Command::new("python3");
        command.arg("-c").arg("import os,sys,time;print('{\"value\":1}',flush=True)\nwhile not os.path.exists(sys.argv[1]): time.sleep(0.005)\nprint('{\"value\":2}',flush=True)").arg(&release);
        let mut run =
            LocalRun::start_stream(command, scope_fixture(), RunId::new(), Default::default())
                .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let first = loop {
            if let Ok(record) = run.try_record() {
                break record;
            }
            assert!(run.poll().unwrap().is_none());
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(first["value"].as_u64(), Some(1));
        assert!(run.child.child.try_wait().unwrap().is_none());
        std::fs::write(&release, "release").unwrap();
        let outcome = wait_for_outcome(&mut run);
        assert!(outcome.status.success());
        assert!(outcome.capture_failure.is_none());
        assert_eq!(run.try_record().unwrap()["value"].as_u64(), Some(2));
        assert!(outcome.stdout.is_empty());
    }

    #[test]
    fn hosted_cancellation_releases_the_worker_even_with_an_undrained_record_queue() {
        let mut command = Command::new("python3");
        command.arg("-c").arg(
            r#"
import json, os, socket, sys
sock = socket.socket(socket.AF_UNIX)
sock.connect(json.loads(os.environ['MF_RUNNER_RPC_V1'])['socket'])
reply = sock.makefile('rb')
sock.sendall(b'{"get_inputs":{}}\n')
assert json.loads(reply.readline()) == {'inputs': {'values': {}}}
sock.sendall(b'{"output":{"value":1}}\n' * 128 + b'{"flush":{}}\n')
print('waiting for drain', file=sys.stderr, flush=True)
assert not reply.readline()
"#,
        );
        let cancellation = mf_runtime::StreamCancellation::default();
        let mut run = LocalRun::start_invocation(
            command,
            scope_fixture(),
            RunId::new(),
            cancellation.clone(),
            None,
            InvocationIo::Hosted(Default::default()),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !run.capture.view().stderr_tail.contains("waiting for drain") {
            assert!(run.poll().unwrap().is_none() && Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(run.capture.capture.lock().unwrap().spool.is_none());
        cancellation.cancel(
            mf_runtime::StreamExecutionSnafu {
                message: "host stopped",
            }
            .build(),
        );
        let outcome = wait_for_outcome(&mut run);
        assert!(outcome.interrupted && outcome.stdout.is_empty());
    }

    #[test]
    fn hosted_supervision_rejects_stdout_from_a_child_that_ignores_its_grant() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf '{\"value\":1}'; printf 'raw stderr' >&2"]);
        let mut run = LocalRun::start_invocation(
            command,
            scope_fixture(),
            RunId::new(),
            Default::default(),
            None,
            InvocationIo::Hosted(Default::default()),
        )
        .unwrap();
        let outcome = wait_for_outcome(&mut run);
        assert!(outcome.status.success());
        assert!(matches!(
            outcome.capture_failure.as_deref(),
            Some(CaptureFailure::Callback { .. })
        ));
        assert!(
            outcome
                .capture_error
                .unwrap()
                .contains("without completing hosted I/O")
        );
        assert!(outcome.stdout.is_empty() && run.try_record().is_err());
        assert_eq!(outcome.stderr, "raw stderr");
    }

    #[test]
    fn malformed_native_output_keeps_preceding_records_and_typed_diagnostics() {
        let mut command = Command::new("python3");
        command
            .arg("-c")
            .arg("print('{\"value\":1}');print('invalid-json')");
        let mut run =
            LocalRun::start_stream(command, scope_fixture(), RunId::new(), Default::default())
                .unwrap();
        let outcome = wait_for_outcome(&mut run);
        assert!(matches!(
            outcome.capture_failure.as_deref(),
            Some(CaptureFailure::OutputRecord { .. })
        ));
        assert_eq!(run.try_record().unwrap()["value"].as_u64(), Some(1));
    }

    #[test]
    fn a_transient_signal_failure_keeps_reaped_output() {
        let mut command = Command::new("python3");
        command.arg("-c").arg("print('{\"text\":\"complete\"}')");
        let mut run = LocalRun::start(command, scope_fixture(), RunId::new(), 1024).unwrap();
        while run.child.child.try_wait().unwrap().is_none() {
            thread::sleep(Duration::from_millis(1));
        }
        run.kill_error = Some((
            io::Error::from_raw_os_error(nix::libc::EPERM),
            Instant::now() - DRAIN_TIMEOUT,
        ));
        let outcome = wait_for_outcome(&mut run);
        assert!(outcome.status.success());
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&outcome.stdout).unwrap()["text"],
            "complete"
        );
    }

    #[test]
    fn a_persistent_signal_failure_remains_a_typed_supervision_error() {
        let mut command = Command::new("sleep");
        command.arg("20");
        let mut run = LocalRun::start(command, scope_fixture(), RunId::new(), 1024).unwrap();
        run.killed = true;
        run.kill_error = Some((
            io::Error::from_raw_os_error(nix::libc::EPERM),
            Instant::now() - DRAIN_TIMEOUT,
        ));
        assert!(
            matches!(run.poll(), Err(RunError::Supervise { source, .. }) if source.kind() == io::ErrorKind::PermissionDenied)
        );
    }

    #[test]
    fn cancellation_interrupts_native_capture_under_receiver_pressure() {
        for parent in [false, true] {
            let mut command = Command::new("python3");
            command.arg("-c").arg("import json,time;[print(json.dumps({'value':i}),flush=True) for i in range(1000)];time.sleep(20)");
            let cancellation = mf_runtime::StreamCancellation::default();
            let mut run = LocalRun::start_stream(
                command,
                scope_fixture(),
                RunId::new(),
                cancellation.clone(),
            )
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !run.capture.processing() {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(5));
            }
            if parent {
                cancellation.cancel(
                    mf_runtime::StreamExecutionSnafu {
                        message: "host cancelled",
                    }
                    .build(),
                );
            } else {
                run.cancel();
            }
            let outcome = wait_for_outcome(&mut run);
            assert!(outcome.interrupted);
            assert!(outcome.stdout.is_empty());
            assert_eq!(cancellation.failure().is_some(), parent);
        }
    }

    #[test]
    fn cancelled_finite_run_drains_shutdown_stderr_without_open_pipe_error() {
        let mut command = Command::new("python3");
        command.arg("-c").arg(
            "import signal, sys, time\n\
             def on_int(*_): print('shutting down cleanly', file=sys.stderr, flush=True); sys.exit(130)\n\
             signal.signal(signal.SIGINT, on_int)\n\
             print('ready', file=sys.stderr, flush=True)\n\
             time.sleep(20)\n",
        );
        let mut run = LocalRun::start(command, scope_fixture(), RunId::new(), 1024).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !run.capture.view().stderr_tail.contains("ready") {
            assert!(run.poll().unwrap().is_none() && Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        let cancelled_at = Instant::now();
        run.cancel();
        let outcome = wait_for_outcome(&mut run);
        assert!(outcome.interrupted);
        assert!(
            outcome.capture_error.is_none(),
            "{:?}",
            outcome.capture_error
        );
        assert!(outcome.capture_failure.is_none());
        assert!(outcome.stderr.contains("shutting down cleanly"));
        assert!(cancelled_at.elapsed() < DRAIN_TIMEOUT);
    }

    #[test]
    fn cancelled_finite_run_killed_with_sigkill_omits_open_pipe_error() {
        let mut command = Command::new("python3");
        command.arg("-c").arg(
            "import signal, sys, time\n\
             signal.signal(signal.SIGINT, signal.SIG_IGN)\n\
             print('ready', file=sys.stderr, flush=True)\n\
             time.sleep(20)\n",
        );
        let mut run = LocalRun::start(command, scope_fixture(), RunId::new(), 1024).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !run.capture.view().stderr_tail.contains("ready") {
            assert!(run.poll().unwrap().is_none() && Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        run.cancel();
        let outcome = wait_for_outcome(&mut run);
        assert!(outcome.interrupted);
        assert_eq!(outcome.status.signal(), Some(9));
        assert!(
            outcome.capture_error.is_none(),
            "{:?}",
            outcome.capture_error
        );
        assert!(outcome.capture_failure.is_none());
    }

    #[test]
    fn cancelled_idle_stream_run_omits_open_pipe_error() {
        let mut command = Command::new("python3");
        command.arg("-c").arg(
            "import signal, sys, time\n\
             signal.signal(signal.SIGINT, lambda *_: sys.exit(130))\n\
             print('ready', file=sys.stderr, flush=True)\n\
             time.sleep(20)\n",
        );
        let mut run =
            LocalRun::start_stream(command, scope_fixture(), RunId::new(), Default::default())
                .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !run.capture.view().stderr_tail.contains("ready") {
            assert!(run.poll().unwrap().is_none() && Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        let cancelled_at = Instant::now();
        run.cancel();
        let outcome = wait_for_outcome(&mut run);
        assert!(outcome.interrupted);
        assert!(
            outcome.capture_error.is_none(),
            "{:?}",
            outcome.capture_error
        );
        assert!(outcome.capture_failure.is_none());
        assert!(cancelled_at.elapsed() < DRAIN_TIMEOUT);
    }

    #[test]
    fn uncancelled_run_with_leaked_stdout_descendant_reports_open_pipe_error() {
        let mut command = Command::new("python3");
        command.arg("-c").arg(
            "import subprocess, sys\n\
             subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(1.5)'], start_new_session=True, stdout=sys.stdout)\n\
             print('{\"ok\":true}', flush=True)\n",
        );
        let mut run = LocalRun::start(command, scope_fixture(), RunId::new(), 1024).unwrap();
        let outcome = wait_for_outcome(&mut run);
        assert!(!outcome.interrupted);
        assert!(outcome.status.success());
        assert!(matches!(
            outcome.capture_failure.as_deref(),
            Some(CaptureFailure::OpenPipe)
        ));
        assert_eq!(
            outcome.capture_error.as_deref(),
            Some("stdout pipe remained open after the drain deadline")
        );
    }
    use mf_runtime::StdinRequirement;
    use mf_telemetry::{
        Count,
        description::{
            ClusterDescription, DataEdge, ExecutionDescription, ExecutionMode, LoopBodyDescription,
            NodeDescription, WorkflowDescription, WorkflowDescriptionVersion,
        },
        event::{Event as LifecycleKind, LifecycleEvent, LoopPathEntry},
        identity::WorkflowId,
    };

    fn scope_fixture() -> WorkflowDescription {
        serde_json::from_value(serde_json::json!({
            "version":"2026-09-29","workflow_id":format!("sha256:{}","e".repeat(64)),
            "nodes":[{"id":"first","kind":"loop.run"},{"id":"second","kind":"loop.run"}],
            "data_edges":[],"control_edges":[],"execution_order":["first","second"],
            "loop_bodies":(["first","second"].map(|id| serde_json::json!({
                "path":[id],"source":"%loop","state_outputs":{"value":"value"},"nodes":[{"id":"%loop","kind":"%loop"},{"id":"source","kind":"fixture.task"},{"id":"target","kind":"fixture.task"}],
                "data_edges":[{"from_node":"source","from_output":"value","to_node":"target","to_input":"input"}],
                "control_edges":[],"execution_order":["%loop","source","target"]
            })))
        })).unwrap()
    }

    fn parallel_fixture(count: usize) -> WorkflowDescription {
        WorkflowDescription {
            order_edges: Vec::new(),
            version: WorkflowDescriptionVersion::V2026_10_23,
            workflow_id: WorkflowId::try_from(format!("sha256:{}", "a".repeat(64))).unwrap(),
            nodes: (0..count)
                .map(|index| NodeDescription {
                    id: format!("parallel-{index}"),
                    kind: "fixture.task".into(),
                })
                .collect(),
            data_edges: Vec::new(),
            control_edges: Vec::new(),
            execution_order: (0..count)
                .map(|index| format!("parallel-{index}"))
                .collect(),
            execution: Some(ExecutionDescription {
                mode: ExecutionMode::Single,
            }),
            loop_bodies: Vec::new(),
            clusters: Vec::new(),
        }
    }

    fn draw_parallel_pips(
        frame: &mut Frame<'_>,
        area: Rect,
        layout: &GraphLayout,
        observations: &[NodeObservation],
        reader: &ObservationReader,
        elapsed_ns: u64,
        views: Vec<ExecutionPip<'_>>,
    ) {
        let scene = PipScene {
            layout,
            nodes: observations,
            reader,
            elapsed_ns,
        };
        let mut grid = PipGrid::default();
        let now = Instant::now();
        grid.draw(frame, area, PipSurface::Graph, scene, &views, now);
        grid.draw(
            frame,
            area,
            PipSurface::Graph,
            scene,
            &views,
            now + pips::MOTION,
        );
    }

    fn render_parallel_pips_for_layout(
        layout: &GraphLayout,
        observations: &[NodeObservation],
        description: &WorkflowDescription,
        snapshot: &StateSnapshot,
        receiver: &ObservationReader,
        width: u16,
        height: u16,
    ) -> String {
        let mut terminal =
            Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                draw_parallel_pips(
                    frame,
                    frame.area(),
                    layout,
                    observations,
                    receiver,
                    1_000_000_000,
                    execution_pips(layout, observations, description, snapshot),
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn render_parallel_pips(
        description: &WorkflowDescription,
        snapshot: &StateSnapshot,
        receiver: &ObservationReader,
        width: u16,
        height: u16,
    ) -> String {
        let layout = GraphLayout::with_view(description, ConnectionView::Execution).unwrap();
        render_parallel_pips_for_layout(
            &layout,
            &snapshot.nodes,
            description,
            snapshot,
            receiver,
            width,
            height,
        )
    }

    fn render_chat_execution(view: &ObservationView, snapshot: &StateSnapshot) -> String {
        let reader = ObservationReader::detached(view.description.clone(), RunId::new()).unwrap();
        render_chat_execution_at(view, &reader, snapshot, Instant::now())
    }

    fn render_chat_execution_at(
        view: &ObservationView,
        reader: &ObservationReader,
        snapshot: &StateSnapshot,
        now: Instant,
    ) -> String {
        let (width, height) = (128, 64);
        let mut terminal =
            Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                view.render_execution_snapshot(
                    frame,
                    frame.area(),
                    ExecutionFrame {
                        reader,
                        snapshot,
                        elapsed: Duration::from_secs(1),
                        phase: "Running",
                    },
                    now,
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn iteration_inside_loop_keeps_the_selected_pass_and_stream_invocation() {
        use crate::state::{IterationEvent, IterationRecord, LoopPassObservation, SessionState};
        use mf_telemetry::{event::NodeIdentity, iteration::IterationContext};

        let description: WorkflowDescription = serde_json::from_value(serde_json::json!({
            "version":"2026-10-23", "workflow_id":format!("sha256:{}", "9".repeat(64)),
            "execution":{"mode":"single"},
            "nodes":[{"id":"repeat","kind":"loop.run"}],
            "execution_order":["repeat"], "data_edges":[], "control_edges":[],
            "loop_bodies":[
                {"path":["repeat"], "source":"%loop", "state_outputs":{"value":"value"}, "nodes":[{"id":"%loop","kind":"%loop"},{"id":"each","kind":"builtin.iteration"}],
                 "execution_order":["%loop","each"], "data_edges":[], "control_edges":[]},
                {"path":["repeat","each"], "source":"%iteration", "nodes":[{"id":"%iteration","kind":"builtin.iteration_input"},{"id":"work","kind":"fixture.work"}],
                 "execution_order":["%iteration","work"], "data_edges":[], "control_edges":[]}
            ]
        })).unwrap();
        let mut state = SessionState::new(description.clone(), RunId::new()).unwrap();
        for index in 0..2 {
            let parent = vec![LoopPathEntry::Loop {
                loop_id: "repeat".into(),
                index: Count::try_from(index).unwrap(),
            }];
            state
                .apply_iteration(IterationRecord {
                    context: IterationContext {
                        invocation: Count::try_from(index + 1).unwrap(),
                        iteration_path: vec!["repeat".into(), "each".into()],
                        body_path: vec!["repeat".into(), "each".into()],
                        parent_path: parent,
                        parent_stream_invocation: Some(index as u64 + 11),
                        index: Count::ZERO,
                        sequence: Count::try_from(1).unwrap(),
                        elapsed_ns: Count::try_from(index + 1).unwrap(),
                    },
                    event: IterationEvent::NodeStarted {
                        node: NodeIdentity {
                            id: "work".into(),
                            kind: "fixture.work".into(),
                            path: Vec::new(),
                        },
                        selected_inputs: Vec::new(),
                    },
                    correlation: None,
                })
                .unwrap();
        }
        let mut snapshot = state.snapshot();
        snapshot.loop_passes = (0..2)
            .map(|index| LoopPassObservation {
                path: vec![LoopPathEntry::Loop {
                    loop_id: "repeat".into(),
                    index: Count::try_from(index).unwrap(),
                }],
                nodes: Vec::new(),
                started: true,
                outcome: None,
                interrupted: false,
                stream_invocation: Some(index as u64 + 11),
                compact_statuses: Vec::new(),
            })
            .collect();
        let body = vec!["repeat".into(), "each".into()];
        let parent = vec!["repeat".into()];
        for (offset, invocation, stream) in [(1, 1, 11), (0, 2, 12)] {
            let offsets = BTreeMap::from([(parent.clone(), offset)]);
            let item = iteration_for_scope(&snapshot, &body, &offsets, &BTreeMap::new()).unwrap();
            assert_eq!(
                item.identity.invocation,
                Count::try_from(invocation).unwrap()
            );
            assert_eq!(item.parent_stream_invocation, Some(stream));
        }
        let mut view = ObservationView::new(&description).unwrap();
        view.expand_all_bodies();
        view.state.selected = view
            .root
            .display_index_for_scoped_node(&parent, "each")
            .unwrap();
        view.state.sync_scope(&view.root);
        view.state
            .iteration_items
            .insert(body.clone(), snapshot.iterations.items[1].identity.clone());
        view.state.pass_offsets.insert(body.clone(), 1);
        view.handle_navigation(
            KeyCode::Char('['),
            &snapshot,
            &TraceSnapshot::default(),
            &LogSnapshot::default(),
        );
        assert_eq!(view.state.pass_offset, 1);
        assert!(!view.state.iteration_items.contains_key(&body));
        assert!(!view.state.pass_offsets.contains_key(&body));
        let selected = iteration_for_scope(
            &snapshot,
            &body,
            &view.state.history_offsets(),
            &view.state.iteration_items,
        )
        .unwrap();
        assert_eq!(selected.identity.invocation, Count::try_from(1).unwrap());
    }

    #[test]
    fn inline_iteration_tracks_parallel_items_and_focuses_folded_owners() {
        use crate::state::{IterationEvent, IterationRecord, SessionState};
        use mf_telemetry::{event::NodeIdentity, iteration::IterationContext};
        let description: WorkflowDescription = serde_json::from_value(serde_json::json!({
            "version":"2026-10-23", "workflow_id":format!("sha256:{}", "9".repeat(64)),
            "execution":{"mode":"single"}, "nodes":[{"id":"each","kind":"builtin.iteration"},{"id":"other","kind":"builtin.iteration"}],
            "execution_order":["each","other"], "data_edges":[], "control_edges":[],
            "loop_bodies":(["each", "other"].map(|id| serde_json::json!({"path":[id], "source":"%iteration", "nodes":[{"id":"%iteration","kind":"builtin.iteration_input"},{"id":"work","kind":"fixture.work"}],
            "execution_order":["%iteration","work"], "data_edges":[], "control_edges":[]})))
        })).unwrap();
        let run = RunId::new();
        let mut state = SessionState::new(description.clone(), run).unwrap();
        let started = || IterationEvent::NodeStarted {
            node: NodeIdentity {
                id: "work".into(),
                kind: "fixture.work".into(),
                path: Vec::new(),
            },
            selected_inputs: Vec::new(),
        };
        let mut apply = |index: i64, sequence: i64, event| {
            state
                .apply_iteration(IterationRecord {
                    context: IterationContext {
                        invocation: Count::try_from(1).unwrap(),
                        iteration_path: vec!["each".into()],
                        body_path: vec!["each".into()],
                        parent_path: Vec::new(),
                        parent_stream_invocation: None,
                        index: Count::try_from(index).unwrap(),
                        sequence: Count::try_from(sequence).unwrap(),
                        elapsed_ns: Count::try_from(sequence).unwrap(),
                    },
                    event,
                    correlation: None,
                })
                .unwrap();
        };
        apply(0, 1, IterationEvent::ItemStarted);
        apply(0, 2, started());
        apply(1, 3, IterationEvent::ItemStarted);
        apply(1, 4, started());
        let snapshot = state.snapshot();
        let mut view = ObservationView::new(&description).unwrap();
        let body = vec!["each".to_owned()];
        assert_eq!(
            view.root
                .body_display(view.root.display_index_for_node_id("each").unwrap()),
            Some(BodyDisplay::Hidden)
        );
        view.expand_all_bodies();
        let work = view
            .root
            .display_index_for_scoped_node(&body, "work")
            .unwrap();
        view.state.follow_latest(&snapshot, &view.root);
        assert_eq!(view.state.selected, work);
        assert_eq!(view.state.iteration_items[&body].index.get(), 1);
        let nodes = inline_observations_with_items(
            &view.root,
            &description,
            &snapshot,
            &view.state.history_offsets(),
            &view.state.iteration_items,
        );
        let source = view.root.sources(work)[0];
        assert_eq!(nodes[source].status, NodeStatus::Running);
        let receiver = LoopbackReceiver::bind(description.clone(), run).unwrap();
        let reader = receiver.reader();
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(128, 64)).unwrap();
        terminal
            .draw(|frame| {
                draw_parallel_pips(
                    frame,
                    frame.area(),
                    &view.root,
                    &nodes,
                    &reader,
                    1_000_000,
                    execution_pips(&view.root, &nodes, &description, &snapshot),
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let text = (0..64)
            .map(|y| {
                (0..128)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(text.matches(" Running: ").count(), 2, "{text}");
        assert!(
            text.contains("item 0 · call 1") && text.contains("item 1 · call 1"),
            "{text}"
        );
        view.handle_navigation(
            KeyCode::Char('['),
            &snapshot,
            &TraceSnapshot::default(),
            &LogSnapshot::default(),
        );
        assert_eq!(view.state.iteration_items[&body].index.get(), 0);
        view.handle_navigation(
            KeyCode::Char(']'),
            &snapshot,
            &TraceSnapshot::default(),
            &LogSnapshot::default(),
        );
        assert_eq!(view.state.iteration_items[&body].index.get(), 1);
        view.handle_navigation(
            KeyCode::Char('['),
            &snapshot,
            &TraceSnapshot::default(),
            &LogSnapshot::default(),
        );
        let selected = view.state.selected;
        state
            .apply_iteration(IterationRecord {
                context: IterationContext {
                    invocation: Count::try_from(2).unwrap(),
                    iteration_path: vec!["other".into()],
                    body_path: vec!["other".into()],
                    parent_path: Vec::new(),
                    parent_stream_invocation: None,
                    index: Count::ZERO,
                    sequence: Count::try_from(1).unwrap(),
                    elapsed_ns: Count::try_from(5).unwrap(),
                },
                event: started(),
                correlation: None,
            })
            .unwrap();
        view.state.follow_latest(&state.snapshot(), &view.root);
        assert_eq!(view.state.selected, selected);
        assert_eq!(view.state.iteration_items[&body].index.get(), 0);
        view.set_body_state(&body, BodyDisplay::Hidden).unwrap();
        let owner = view
            .root
            .display_index_for_scoped_node(&[], "each")
            .unwrap();
        let mut folded = ViewState::default();
        folded.follow_latest(&snapshot, &view.root);
        assert_eq!(folded.selected, owner);
        let nodes = inline_observations_with_items(
            &view.root,
            &description,
            &snapshot,
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        terminal
            .draw(|frame| {
                draw_parallel_pips(
                    frame,
                    frame.area(),
                    &view.root,
                    &nodes,
                    &reader,
                    1_000_000,
                    execution_pips(&view.root, &nodes, &description, &snapshot),
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let text = (0..64)
            .map(|y| {
                (0..128)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(text.matches(" Running: ").count(), 2, "{text}");
    }

    #[test]
    fn nested_call_in_iteration_focuses_the_visible_child_or_folded_call() {
        use crate::state::{IterationEvent, IterationRecord, SessionState};
        use mf_telemetry::{event::NodeIdentity, iteration::IterationContext};
        let description: WorkflowDescription = serde_json::from_value(serde_json::json!({
            "version":"2026-10-23", "workflow_id":format!("sha256:{}", "9".repeat(64)),
            "execution":{"mode":"single"}, "nodes":[{"id":"each","kind":"builtin.iteration"}],
            "execution_order":["each"], "data_edges":[], "control_edges":[],
            "loop_bodies":[
                {"path":["each"], "source":"%iteration", "nodes":[{"id":"%iteration","kind":"builtin.iteration_input"},{"id":"call","kind":"workflow.call"}],
                 "execution_order":["%iteration","call"], "data_edges":[], "control_edges":[]},
                {"path":["each","call"], "nodes":[{"id":"work","kind":"fixture.work"}],
                 "execution_order":["work"], "data_edges":[], "control_edges":[]}
            ]
        })).unwrap();
        let mut state = SessionState::new(description.clone(), RunId::new()).unwrap();
        let node = NodeIdentity {
            id: "work".into(),
            kind: "fixture.work".into(),
            path: Vec::new(),
        };
        let record = |sequence: i64, event| IterationRecord {
            context: IterationContext {
                invocation: Count::try_from(1).unwrap(),
                iteration_path: vec!["each".into()],
                body_path: vec!["each".into(), "call".into()],
                parent_path: Vec::new(),
                parent_stream_invocation: None,
                index: Count::ZERO,
                sequence: Count::try_from(sequence).unwrap(),
                elapsed_ns: Count::try_from(sequence).unwrap(),
            },
            event,
            correlation: None,
        };
        for index in 0..2 {
            let mut parent = record(
                index * 2 + 1,
                IterationEvent::NodeStarted {
                    node: NodeIdentity {
                        id: "call".into(),
                        kind: "workflow.call".into(),
                        path: Vec::new(),
                    },
                    selected_inputs: Vec::new(),
                },
            );
            parent.context.index = Count::try_from(index).unwrap();
            parent.context.body_path = vec!["each".into()];
            state.apply_iteration(parent).unwrap();
            let mut child = record(
                index * 2 + 2,
                IterationEvent::NodeStarted {
                    node: node.clone(),
                    selected_inputs: Vec::new(),
                },
            );
            child.context.index = Count::try_from(index).unwrap();
            state.apply_iteration(child).unwrap();
        }
        let mut view = ObservationView::new(&description).unwrap();
        let snapshot = state.snapshot();
        view.state.follow_latest(&snapshot, &view.root);
        assert!(view.root.node_path(view.state.selected).is_empty());
        assert_eq!(view.root.nodes()[view.state.selected].id, "each");
        view.expand_all_bodies();
        view.state.latest_iteration_revision = 0;
        view.state.follow_latest(&snapshot, &view.root);
        assert_eq!(view.root.node_path(view.state.selected), ["each", "call"]);
        assert_eq!(view.root.nodes()[view.state.selected].id, "work");
        let nodes = inline_observations_with_items(
            &view.root,
            &description,
            &snapshot,
            &view.state.history_offsets(),
            &view.state.iteration_items,
        );
        let receiver = LoopbackReceiver::bind(description.clone(), RunId::new()).unwrap();
        let reader = receiver.reader();
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(128, 64)).unwrap();
        terminal
            .draw(|frame| {
                draw_parallel_pips(
                    frame,
                    frame.area(),
                    &view.root,
                    &nodes,
                    &reader,
                    1_000_000,
                    execution_pips(&view.root, &nodes, &description, &snapshot),
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let text = (0..64)
            .map(|y| {
                (0..128)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(text.matches(" Running: ").count(), 2, "{text}");
        assert!(
            text.contains("item 0 · call 1") && text.contains("item 1 · call 1"),
            "{text}"
        );
        view.set_body_state(&["each".into(), "call".into()], BodyDisplay::Hidden)
            .unwrap();
        state
            .apply_iteration(record(
                5,
                IterationEvent::NodeFinished {
                    node,
                    outcome: mf_telemetry::event::Outcome::Succeeded,
                    duration_ns: None,
                    produced_ports: Vec::new(),
                    skipped_ports: Vec::new(),
                    failure: None,
                },
            ))
            .unwrap();
        view.state.follow_latest(&state.snapshot(), &view.root);
        assert_eq!(view.root.node_path(view.state.selected), ["each"]);
        assert_eq!(view.root.nodes()[view.state.selected].id, "call");
    }

    #[test]
    fn parallel_pip_grid_adapts_to_running_count_and_window_size() {
        let area = Rect::new(5, 7, 128, 64);
        for count in [2, 4, 10, 16] {
            let (areas, overflow) = parallel_pip_areas(count, area);
            assert_eq!(areas.len(), count);
            assert_eq!(overflow, 0);
            assert!(areas.iter().all(|rect| {
                rect.x >= area.x
                    && rect.y >= area.y
                    && rect.right() <= area.right()
                    && rect.bottom() <= area.bottom()
            }));
        }
        let (small, small_overflow) = parallel_pip_areas(6, Rect::new(0, 0, 64, 32));
        assert_eq!(small.len(), 4);
        assert_eq!(small_overflow, 2);
        let (large, large_overflow) = parallel_pip_areas(6, Rect::new(0, 0, 192, 64));
        assert_eq!(large.len(), 6);
        assert_eq!(large_overflow, 0);
        assert!(parallel_pip_areas(1, area).0.is_empty());
        assert_eq!(parallel_pip_areas(3, Rect::default()).0, Vec::new());
        assert_eq!(parallel_pip_areas(3, Rect::new(0, 0, 31, 7)).1, 3);
        assert_eq!(
            centered_offset(
                GraphRect {
                    x: 40,
                    y: 20,
                    width: 24,
                    height: 4
                },
                (50, 10)
            ),
            (27, 17)
        );
        assert_eq!(
            centered_offset(
                GraphRect {
                    x: 0,
                    y: 0,
                    width: 4,
                    height: 4
                },
                (50, 10)
            ),
            (0, 0)
        );
    }

    #[test]
    fn parallel_pips_render_eligible_nodes_and_report_overflow() {
        let description = parallel_fixture(6);
        let receiver = LoopbackReceiver::bind(description.clone(), RunId::new()).unwrap();
        let reader = receiver.reader();
        let mut snapshot = crate::state::SessionState::new(description.clone(), RunId::new())
            .unwrap()
            .snapshot();
        snapshot.nodes[0].status = NodeStatus::Running;
        assert!(
            !render_parallel_pips(&description, &snapshot, &reader, 128, 64).contains("Running:")
        );
        snapshot.nodes[1].status = NodeStatus::Running;
        let text = render_parallel_pips(&description, &snapshot, &reader, 128, 64);
        assert_eq!(text.matches(" Running: ").count(), 2, "{text}");
        assert!(text.contains(" Running: parallel-0 "), "{text}");
        assert!(text.contains(" Running: parallel-1 "), "{text}");
        snapshot.nodes[1].status = NodeStatus::Succeeded;
        assert!(
            !render_parallel_pips(&description, &snapshot, &reader, 128, 64).contains("Running:")
        );
        for node in &mut snapshot.nodes {
            node.status = NodeStatus::Running;
        }
        let small = render_parallel_pips(&description, &snapshot, &reader, 64, 32);
        assert_eq!(small.matches(" Running: ").count(), 4, "{small}");
        assert!(small.contains("+2 more"), "{small}");
        let large = render_parallel_pips(&description, &snapshot, &reader, 192, 64);
        assert_eq!(large.matches(" Running: ").count(), 6, "{large}");
        assert!(!large.contains("more"), "{large}");
        for (width, height) in [(0, 0), (1, 1), (31, 7), (64, 16)] {
            render_parallel_pips(&description, &snapshot, &reader, width, height);
        }
        assert_observation_and_chat_pips_include_running_nodes_in_a_folded_body();
        assert_observation_pips_include_every_running_member_of_a_folded_cluster();
    }

    #[test]
    fn pip_motion_and_hitboxes_follow_the_clock_after_parallelism_ends() {
        let description = parallel_fixture(2);
        let reader = ObservationReader::detached(description.clone(), RunId::new()).unwrap();
        let mut snapshot = reader.snapshot();
        for node in &mut snapshot.nodes {
            node.status = NodeStatus::Running;
        }
        let layout = GraphLayout::with_view(&description, ConnectionView::Execution).unwrap();
        let views = execution_pips(&layout, &snapshot.nodes, &description, &snapshot);
        let scene = PipScene {
            layout: &layout,
            nodes: &snapshot.nodes,
            reader: &reader,
            elapsed_ns: 0,
        };
        let mut grid = PipGrid::default();
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 32)).unwrap();
        let area = Rect::new(4, 2, 92, 26);
        let mut draw = |running, now| {
            let mut hitboxes = Vec::new();
            terminal
                .draw(|frame| {
                    hitboxes = grid.draw(
                        frame,
                        area,
                        PipSurface::Graph,
                        scene,
                        &views[..running],
                        now,
                    );
                })
                .unwrap();
            (hitboxes, buffer_text(terminal.backend().buffer()))
        };
        let entered = Instant::now();
        let (entering, text) = draw(2, entered);
        assert_eq!(text.matches(" Running: ").count(), 2, "{text}");
        let (settled, _) = draw(2, entered + pips::MOTION);
        assert_eq!(settled, parallel_pip_areas(2, area).0);
        for (visible, full) in entering.iter().zip(&settled) {
            assert_eq!(visible.bottom(), full.bottom());
            assert!(visible.height < full.height);
        }

        let left = entered + pips::MOTION + Duration::from_millis(1);
        let (holding, text) = draw(1, left);
        assert_eq!(holding, settled);
        assert_eq!(text.matches(" Recent: ").count(), 2, "{text}");
        assert!(!text.contains(" Running: "), "{text}");
        assert_eq!(draw(1, left + pips::LINGER).0, settled);
        let (retracting, _) = draw(0, left + pips::LINGER + pips::MOTION * 3 / 4);
        for (visible, full) in retracting.iter().zip(&settled) {
            assert_eq!(visible.bottom(), full.bottom());
            assert!(visible.height < full.height);
        }
        assert_eq!(retracting.len(), 2);
        let (gone, text) = draw(0, left + pips::LINGER + pips::MOTION);
        assert!(gone.is_empty());
        assert!(!text.contains(" Recent: "), "{text}");
    }

    #[test]
    fn parallel_pips_deduplicate_collapsed_clusters_and_use_supplied_body_observations() {
        let mut description = parallel_fixture(3);
        description.clusters = vec![ClusterDescription {
            collapsed: false,
            label: "parallel group".into(),
            annotation: "Parallel branches".into(),
            nodes: vec!["parallel-0".into(), "parallel-1".into()],
        }];
        let layout = GraphLayout::with_view_and_collapsed(
            &description,
            ConnectionView::Execution,
            &BTreeSet::from([0]),
        )
        .unwrap();
        let mut snapshot = crate::state::SessionState::new(description.clone(), RunId::new())
            .unwrap()
            .snapshot();
        snapshot.nodes[0].status = NodeStatus::Running;
        snapshot.nodes[1].status = NodeStatus::Running;
        assert_eq!(running_display_nodes(&layout, &snapshot.nodes).len(), 1);
        snapshot.nodes[2].status = NodeStatus::Running;
        assert_eq!(running_display_nodes(&layout, &snapshot.nodes).len(), 2);

        let description = scope_fixture();
        let body = GraphLayout::from_loop_body(&description, &["first".into()]).unwrap();
        let mut observations: Vec<_> = body
            .all_nodes()
            .iter()
            .map(|node| NodeObservation::pending(&node.id, &node.kind))
            .collect();
        observations[1].status = NodeStatus::Running;
        observations[2].status = NodeStatus::Running;
        assert_eq!(running_display_nodes(&body, &observations), vec![1, 2]);
        assert_observation_pips_include_every_running_member_of_a_folded_cluster();
    }

    fn assert_observation_pips_include_every_running_member_of_a_folded_cluster() {
        let mut description = parallel_fixture(2);
        description.clusters = vec![ClusterDescription {
            collapsed: false,
            label: "parallel group".into(),
            annotation: "Parallel branches".into(),
            nodes: vec!["parallel-0".into(), "parallel-1".into()],
        }];
        let mut view = ObservationView::new(&description).unwrap();
        view.state.selected = view.root.display_index_for_node_id("parallel-0").unwrap();
        view.toggle_cluster().unwrap();
        assert!(view.root.is_collapsed_cluster(view.state.selected));

        let mut snapshot = crate::state::SessionState::new(description.clone(), RunId::new())
            .unwrap()
            .snapshot();
        snapshot.nodes[0].status = NodeStatus::Running;
        snapshot.nodes[1].status = NodeStatus::Running;
        let observations =
            inline_observations(&view.pip_layout, &description, &snapshot, &BTreeMap::new());
        let receiver = LoopbackReceiver::bind(description, RunId::new()).unwrap();
        let text = render_parallel_pips_for_layout(
            &view.pip_layout,
            &observations,
            &view.description,
            &snapshot,
            &receiver.reader(),
            128,
            64,
        );
        assert_eq!(text.matches(" Running: ").count(), 2, "{text}");
        assert!(text.contains(" Running: parallel-0 "), "{text}");
        assert!(text.contains(" Running: parallel-1 "), "{text}");
    }

    fn assert_observation_and_chat_pips_include_running_nodes_in_a_folded_body() {
        let description = scope_fixture();
        let mut view = ObservationView::new(&description).unwrap();
        view.set_body_state(&["first".into()], BodyDisplay::Hidden)
            .unwrap();
        assert!(
            view.root
                .display_index_for_scoped_node(&["first".into()], "source")
                .is_none()
        );

        let mut snapshot = crate::state::SessionState::new(description.clone(), RunId::new())
            .unwrap()
            .snapshot();
        snapshot.nodes[0].status = NodeStatus::Running;
        let mut source = NodeObservation::pending("source", "fixture.task");
        source.status = NodeStatus::Running;
        let mut target = NodeObservation::pending("target", "fixture.task");
        target.status = NodeStatus::Running;
        snapshot.loop_passes = vec![LoopPassObservation {
            path: vec![LoopPathEntry::Loop {
                loop_id: "first".into(),
                index: Count::ZERO,
            }],
            nodes: vec![source, target],
            started: true,
            outcome: None,
            interrupted: false,
            stream_invocation: None,
            compact_statuses: Vec::new(),
        }];

        let observations =
            inline_observations(&view.pip_layout, &description, &snapshot, &BTreeMap::new());
        let receiver = LoopbackReceiver::bind(description, RunId::new()).unwrap();
        let reader = receiver.reader();
        let text = render_parallel_pips_for_layout(
            &view.pip_layout,
            &observations,
            &view.description,
            &snapshot,
            &reader,
            128,
            64,
        );
        assert_eq!(text.matches(" Running: ").count(), 2, "{text}");
        assert!(text.contains(" Running: first / source "), "{text}");
        assert!(text.contains(" Running: first / target "), "{text}");

        let now = Instant::now();
        let chat = render_chat_execution_at(&view, &reader, &snapshot, now);
        assert_eq!(chat.matches(" Running: ").count(), 2, "{chat}");
        assert!(chat.contains(" Running: first / source "), "{chat}");
        assert!(chat.contains(" Running: first / target "), "{chat}");

        snapshot.loop_passes[0].nodes[1].status = NodeStatus::Succeeded;
        let left = now + pips::MOTION;
        let chat = render_chat_execution_at(&view, &reader, &snapshot, left);
        assert_eq!(chat.matches(" Running: ").count(), 1, "{chat}");
        assert!(chat.contains(" Running: first / source "), "{chat}");
        assert!(chat.contains(" Recent: first / target "), "{chat}");
        let chat = render_chat_execution_at(
            &view,
            &reader,
            &snapshot,
            left + pips::LINGER + pips::MOTION,
        );
        assert!(chat.contains(" Running: first / source "), "{chat}");
        assert!(!chat.contains(" Recent: "), "{chat}");

        let new_run = ObservationReader::detached(view.description.clone(), RunId::new()).unwrap();
        let chat = render_chat_execution_at(
            &view,
            &new_run,
            &new_run.snapshot(),
            left + Duration::from_secs(1),
        );
        assert!(!chat.contains(" Recent: "), "{chat}");
    }

    #[test]
    fn cluster_folding_rebuilds_the_layout_and_preserves_the_selected_member() {
        let description = WorkflowDescription {
            version: WorkflowDescriptionVersion::V2026_10_23,
            workflow_id: WorkflowId::try_from(format!("sha256:{}", "f".repeat(64))).unwrap(),
            execution: Some(ExecutionDescription {
                mode: ExecutionMode::Single,
            }),
            nodes: ["read", "parse", "publish"]
                .map(|id| NodeDescription {
                    id: id.into(),
                    kind: "fixture.task".into(),
                })
                .to_vec(),
            data_edges: vec![
                DataEdge {
                    exclusive: false,
                    from_node: "read".into(),
                    from_output: "value".into(),
                    to_node: "parse".into(),
                    to_input: "input".into(),
                },
                DataEdge {
                    exclusive: false,
                    from_node: "parse".into(),
                    from_output: "value".into(),
                    to_node: "publish".into(),
                    to_input: "input".into(),
                },
            ],
            control_edges: Vec::new(),
            order_edges: Vec::new(),
            execution_order: vec!["read".into(), "parse".into(), "publish".into()],
            loop_bodies: Vec::new(),
            clusters: vec![ClusterDescription {
                collapsed: false,
                label: "Load".into(),
                annotation: "Read and parse the input.".into(),
                nodes: vec!["read".into(), "parse".into()],
            }],
        };
        let mut view = ObservationView::new(&description).unwrap();
        view.state.selected = view.root.display_index_for_node_id("parse").unwrap();
        view.toggle_cluster().unwrap();
        assert!(view.root.clusters()[0].collapsed);
        assert!(view.root.is_collapsed_cluster(view.state.selected));
        assert_eq!(view.root.sources(view.state.selected), &[0, 1]);

        view.toggle_cluster().unwrap();
        assert!(!view.root.clusters()[0].collapsed);
        assert_eq!(view.root.nodes()[view.state.selected].id, "parse");
        assert_eq!(view.root.nodes().len(), description.nodes.len());
    }

    #[test]
    fn root_cluster_defaults_toggle_with_c_and_remain_session_local() {
        for initially_collapsed in [false, true] {
            let mut description = parallel_fixture(3);
            description.version = WorkflowDescriptionVersion::V2026_11_11;
            description.clusters = vec![ClusterDescription {
                label: "Parallel work".into(),
                annotation: "Independent tasks.".into(),
                nodes: vec!["parallel-0".into(), "parallel-1".into()],
                collapsed: initially_collapsed,
            }];
            let original = description.clone();
            let mut snapshot = crate::state::SessionState::new(description.clone(), RunId::new())
                .unwrap()
                .snapshot();
            snapshot.nodes[0].status = NodeStatus::Running;
            snapshot.nodes[1].status = NodeStatus::Running;
            let traces = TraceSnapshot::default();
            let logs = LogSnapshot::default();
            let mut view = ObservationView::new(&description).unwrap();
            view.state.selected = view.root.display_index_for_node_id("parallel-1").unwrap();
            assert_eq!(view.root.clusters()[0].collapsed, initially_collapsed);
            assert_eq!(view.execution.clusters()[0].collapsed, initially_collapsed);
            assert_eq!(
                view.root.nodes().len(),
                if initially_collapsed { 2 } else { 3 }
            );
            assert!(
                view.pip_layout
                    .clusters()
                    .iter()
                    .all(|cluster| !cluster.collapsed)
            );
            assert_eq!(view.pip_layout.nodes().len(), 3);
            let initial_pips = render_chat_execution(&view, &snapshot);
            assert!(
                initial_pips.contains(" Running: parallel-0 "),
                "{initial_pips}"
            );
            assert!(
                initial_pips.contains(" Running: parallel-1 "),
                "{initial_pips}"
            );

            for collapsed in [
                initially_collapsed,
                !initially_collapsed,
                initially_collapsed,
            ] {
                assert_eq!(view.root.clusters()[0].collapsed, collapsed);
                assert_eq!(view.execution.clusters()[0].collapsed, collapsed);
                assert_eq!(view.collapsed[&Vec::new()].contains(&0), collapsed);
                for _ in 0..3 {
                    view.handle_navigation(KeyCode::Char('e'), &snapshot, &traces, &logs);
                    assert!(view.state.graph_notice.is_none());
                    assert_eq!(view.root.clusters()[0].collapsed, collapsed);
                    assert_eq!(view.execution.clusters()[0].collapsed, collapsed);
                    assert_eq!(
                        view.root.is_collapsed_cluster(view.state.selected),
                        collapsed
                    );
                    if !collapsed {
                        assert_eq!(
                            view.root.nodes()[view.state.selected].id,
                            if initially_collapsed {
                                "parallel-0"
                            } else {
                                "parallel-1"
                            }
                        );
                    }
                    assert!(
                        view.pip_layout
                            .clusters()
                            .iter()
                            .all(|cluster| !cluster.collapsed)
                    );
                    assert_eq!(view.pip_layout.nodes().len(), 3);
                }
                let text = render_chat_execution(&view, &snapshot);
                assert!(text.contains(" Running: parallel-0 "), "{text}");
                assert!(text.contains(" Running: parallel-1 "), "{text}");
                assert_eq!(view.description, original);
                view.handle_navigation(KeyCode::Char('c'), &snapshot, &traces, &logs);
                assert!(view.state.graph_notice.is_none());
            }
            assert_eq!(description, original);
            assert_eq!(view.description, original);
            assert_eq!(
                ObservationView::new(&description).unwrap().root.clusters()[0].collapsed,
                initially_collapsed
            );
        }
    }

    #[test]
    fn authored_cluster_defaults_fold_root_and_body_without_changing_the_description() {
        let mut description = scope_fixture();
        description.version = WorkflowDescriptionVersion::V2026_11_11;
        description.execution = Some(ExecutionDescription {
            mode: ExecutionMode::Single,
        });
        description.clusters = vec![ClusterDescription {
            label: "Loops".into(),
            annotation: "Loop containers.".into(),
            nodes: vec!["first".into(), "second".into()],
            collapsed: true,
        }];
        description.loop_bodies[0].clusters = vec![ClusterDescription {
            label: "Initial values".into(),
            annotation: "Supporting body values.".into(),
            nodes: vec!["source".into(), "target".into()],
            collapsed: true,
        }];
        let original = description.clone();
        let mut view = ObservationView::new(&description).unwrap();
        assert_eq!(view.collapsed[&Vec::new()], BTreeSet::from([0]));
        assert_eq!(view.collapsed[&vec!["first".into()]], BTreeSet::from([0]));
        assert!(view.root.clusters().iter().all(|cluster| cluster.collapsed));
        assert!(view.execution.clusters()[0].collapsed);
        assert!(
            view.pip_layout
                .clusters()
                .iter()
                .all(|cluster| !cluster.collapsed)
        );

        view.toggle_cluster().unwrap();
        assert!(!view.root.clusters()[0].collapsed);
        assert!(!view.collapsed[&Vec::new()].contains(&0));
        assert_eq!(view.description, original);
        assert!(description.clusters[0].collapsed);
        assert!(description.loop_bodies[0].clusters[0].collapsed);
    }

    #[test]
    fn default_summary_without_static_routes_starts_folded_and_keeps_its_body_in_pips() {
        let description = scope_fixture();
        let snapshot = crate::state::SessionState::new(description.clone(), RunId::new())
            .unwrap()
            .snapshot();
        let mut view = ObservationView::new(&description).unwrap();
        let first = view.root.display_index_for_node_id("first").unwrap();
        let second = view.root.display_index_for_node_id("second").unwrap();
        assert_eq!(view.root.body_display(first), Some(BodyDisplay::Hidden));
        assert!(!view.root.can_summarize_body(first));
        assert_eq!(view.root.body_display(second), Some(BodyDisplay::Hidden));
        assert_eq!(
            view.execution
                .body_display(view.execution.display_index_for_node_id("first").unwrap()),
            Some(BodyDisplay::Hidden)
        );
        let path = ["first".into()];
        assert!(
            view.root
                .display_index_for_scoped_node(&path, "target")
                .is_none()
        );
        assert!(
            view.pip_layout
                .display_index_for_scoped_node(&path, "target")
                .is_some()
        );

        view.state.selected = first;
        for expected in [BodyDisplay::Expanded, BodyDisplay::Hidden] {
            view.handle_navigation(
                KeyCode::Char('c'),
                &snapshot,
                &TraceSnapshot::default(),
                &LogSnapshot::default(),
            );
            assert_eq!(view.root.body_display(view.state.selected), Some(expected));
        }
        assert_eq!(view.description, description);
    }

    #[test]
    fn nested_cluster_defaults_are_scoped_and_survive_body_folds_and_view_changes() {
        let mut description: WorkflowDescription = serde_json::from_value(serde_json::json!({
            "version":"2026-11-11", "workflow_id":format!("sha256:{}", "9".repeat(64)),
            "execution":{"mode":"single"},
            "nodes":[{"id":"outer","kind":"workflow.call"}],
            "execution_order":["outer"], "data_edges":[], "control_edges":[],
            "loop_bodies":[
                {"path":["outer"], "nodes":[{"id":"source","kind":"fixture.task"},{"id":"inner","kind":"workflow.call"},{"id":"target","kind":"fixture.task"}],
                 "execution_order":["source","inner","target"], "data_edges":[], "control_edges":[]},
                {"path":["outer","inner"], "nodes":[{"id":"source","kind":"fixture.task"},{"id":"target","kind":"fixture.task"}],
                 "execution_order":["source","target"], "data_edges":[], "control_edges":[]}
            ]
        })).unwrap();
        for (index, body) in description.loop_bodies.iter_mut().enumerate() {
            body.clusters = vec![ClusterDescription {
                label: "Work".into(),
                annotation: "Scope-local work.".into(),
                nodes: vec!["source".into(), "target".into()],
                collapsed: index == 1,
            }];
        }
        let original = description.clone();
        let outer = vec!["outer".into()];
        let inner = vec!["outer".into(), "inner".into()];
        let snapshot = crate::state::SessionState::new(description.clone(), RunId::new())
            .unwrap()
            .snapshot();
        let traces = TraceSnapshot::default();
        let logs = LogSnapshot::default();
        let mut view = ObservationView::new(&description).unwrap();
        view.expand_all_bodies();
        assert!(view.collapsed[&outer].is_empty());
        assert_eq!(view.collapsed[&inner], BTreeSet::from([0]));
        assert!(
            !view.root.is_collapsed_cluster(
                view.root
                    .display_index_for_scoped_node(&outer, "source")
                    .unwrap()
            )
        );
        view.state.selected = view
            .root
            .display_index_for_scoped_node(&inner, "target")
            .unwrap();
        assert!(view.root.is_collapsed_cluster(view.state.selected));
        view.handle_navigation(KeyCode::Char('c'), &snapshot, &traces, &logs);
        assert!(view.state.graph_notice.is_none());
        assert!(!view.root.is_collapsed_cluster(view.state.selected));

        for collapsed in [false, true, false] {
            assert_eq!(view.collapsed[&inner].contains(&0), collapsed);
            for _ in 0..3 {
                view.set_body_state(&outer, BodyDisplay::Hidden).unwrap();
                assert!(
                    view.root
                        .display_index_for_scoped_node(&inner, "source")
                        .is_none()
                );
                view.switch_connections().unwrap();
                view.set_body_state(&outer, BodyDisplay::Expanded).unwrap();
                view.state.selected = view
                    .root
                    .display_index_for_scoped_node(&inner, "source")
                    .unwrap();
                assert_eq!(
                    view.root.is_collapsed_cluster(view.state.selected),
                    collapsed
                );
                let cluster = view.root.cluster_of(view.state.selected).unwrap();
                assert_eq!(view.root.cluster_key(cluster), &(inner.clone(), 0));
                assert!(
                    view.pip_layout
                        .clusters()
                        .iter()
                        .all(|cluster| !cluster.collapsed)
                );
                assert!(view.collapsed[&outer].is_empty());
                assert_eq!(view.description, original);
            }
            view.handle_navigation(KeyCode::Char('c'), &snapshot, &traces, &logs);
            assert!(view.state.graph_notice.is_none());
        }
        assert_eq!(description, original);
        assert_eq!(view.description, original);
    }

    #[test]
    fn chat_title_usage_folding_and_view_changes_preserve_selection() {
        let definition = mf_compiler::WorkflowDefinition::from_json(include_str!(
            "../../../examples/chat-title-flow.json"
        ))
        .unwrap();
        let plan = mf_compiler::plan_definition(&definition).unwrap();
        let description = mf_compiler::describe_compiled(&plan).unwrap();
        let snapshot = crate::state::SessionState::new(description.clone(), RunId::new())
            .unwrap()
            .snapshot();
        let mut view = ObservationView::new(&description).unwrap();
        let traces = TraceSnapshot::default();
        let logs = LogSnapshot::default();
        view.state.selected = view.root.display_index_for_node_id("usages").unwrap();
        view.handle_navigation(KeyCode::Char('c'), &snapshot, &traces, &logs);
        assert!(view.state.graph_notice.is_none());
        assert!(view.root.is_collapsed_cluster(view.state.selected));
        for _ in 0..3 {
            view.handle_navigation(KeyCode::Char('e'), &snapshot, &traces, &logs);
            assert!(view.state.graph_notice.is_none());
            assert!(view.root.is_collapsed_cluster(view.state.selected));
        }
        view.handle_navigation(KeyCode::Char('c'), &snapshot, &traces, &logs);
        assert!(view.state.graph_notice.is_none());
        assert_eq!(view.root.nodes()[view.state.selected].id, "usages");
    }

    #[test]
    fn minimap_toggle_preserves_navigation_and_is_consumed_by_help() {
        let description = scope_fixture();
        let snapshot = crate::state::SessionState::new(description.clone(), RunId::new())
            .unwrap()
            .snapshot();
        let mut view = ObservationView::new(&description).unwrap();
        let traces = TraceSnapshot::default();
        let logs = LogSnapshot::default();
        view.state.offset = (12, 8);
        let selected = view.state.selected;
        assert!(!view.state.minimap_hidden);
        view.handle_navigation(KeyCode::Char('m'), &snapshot, &traces, &logs);
        assert!(view.state.minimap_hidden);
        assert_eq!(view.state.offset, (12, 8));
        assert_eq!(view.state.selected, selected);
        view.handle_navigation(KeyCode::Char('e'), &snapshot, &traces, &logs);
        assert!(view.state.minimap_hidden);
        view.state.handle_help(KeyCode::Char('?'));
        assert!(view.state.handle_help(KeyCode::Char('m')));
        assert!(view.state.minimap_hidden);
        view.state.handle_help(KeyCode::Esc);
        view.handle_navigation(KeyCode::Char('m'), &snapshot, &traces, &logs);
        assert!(!view.state.minimap_hidden);
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn mouse_canvas_bounds_follow_rendered_layout_and_resize() {
        let description = scope_fixture();
        let receiver = LoopbackReceiver::bind(description.clone(), RunId::new()).unwrap();
        let reader = receiver.reader();
        let snapshot = reader.snapshot();
        let mut view = ObservationView::new(&description).unwrap();
        let mut terminal = Terminal::with_options(
            CrosstermBackend::new(Box::new(io::sink()) as Box<dyn Write>),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(7, 3, 100, 24)),
            },
        )
        .unwrap();
        let capture = CaptureView {
            stdout_open: false,
            stderr_open: false,
            stderr_tail: String::new(),
            stderr_dropped: 0,
            error: None,
        };
        for (details, warning, expected) in [
            (false, false, Rect::new(7, 4, 100, 21)),
            (true, false, Rect::new(7, 4, 70, 21)),
            (true, true, Rect::new(7, 5, 70, 20)),
        ] {
            view.state.details_visible = details;
            view.state.graph_notice = warning.then(|| "test warning".into());
            draw(
                &mut terminal,
                &view.root,
                &view.pip_layout,
                &description,
                &snapshot,
                &capture,
                Duration::ZERO,
                &mut view.state,
                &reader,
                None,
                Presentation::Live,
            )
            .unwrap();
            assert_eq!(view.state.mouse_graph, expected);
            let offset = view.state.offset;
            // Header, footer and the details pane do not pan the canvas.
            for (x, y) in [(7, 3), (7, 25), (expected.right(), expected.y)] {
                view.handle_mouse(mouse(MouseEventKind::ScrollDown, x, y));
                assert_eq!(view.state.offset, offset);
            }
        }
        // A resize event replaces the fixed viewport before the next draw, so the
        // canvas bounds must follow the new frame area rather than the old one.
        view.state.details_visible = false;
        view.state.graph_notice = None;
        let mut terminal = Terminal::with_options(
            CrosstermBackend::new(Box::new(io::sink()) as Box<dyn Write>),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 80, 20)),
            },
        )
        .unwrap();
        draw(
            &mut terminal,
            &view.root,
            &view.pip_layout,
            &description,
            &snapshot,
            &capture,
            Duration::ZERO,
            &mut view.state,
            &reader,
            None,
            Presentation::Live,
        )
        .unwrap();
        let resized = Rect::new(0, 1, 80, 17);
        assert_eq!(view.state.mouse_graph, resized);
        let offset = view.state.offset;
        view.handle_mouse(mouse(MouseEventKind::ScrollRight, 80, 1));
        assert_eq!(view.state.offset, offset);
        view.handle_mouse(mouse(MouseEventKind::ScrollDown, 0, 1));
        assert_eq!(view.state.offset, (offset.0, offset.1 + 2));
    }

    #[test]
    fn mouse_minimap_blocks_canvas_input_only_while_visible() {
        let description = scope_fixture();
        let receiver = LoopbackReceiver::bind(description.clone(), RunId::new()).unwrap();
        let reader = receiver.reader();
        let snapshot = reader.snapshot();
        let mut view = ObservationView::new(&description).unwrap();
        view.expand_all_bodies();
        let mut terminal = Terminal::with_options(
            CrosstermBackend::new(Box::new(io::sink()) as Box<dyn Write>),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(7, 3, 24, 11)),
            },
        )
        .unwrap();
        let capture = CaptureView {
            stdout_open: false,
            stderr_open: false,
            stderr_tail: String::new(),
            stderr_dropped: 0,
            error: None,
        };
        let render = |view: &mut ObservationView, terminal: &mut Terminal<_>| {
            draw(
                terminal,
                &view.root,
                &view.pip_layout,
                &description,
                &snapshot,
                &capture,
                Duration::ZERO,
                &mut view.state,
                &reader,
                None,
                Presentation::Live,
            )
            .unwrap();
        };
        render(&mut view, &mut terminal);
        let map = GraphView::new(&view.root)
            .minimap(true)
            .minimap_area(view.state.mouse_graph)
            .expect("the graph overflows this small canvas");
        let selected = view
            .root
            .display_index_for_scoped_node(&["second".into()], "target")
            .unwrap();
        let rect = view.root.nodes()[selected].rect;
        // Place the target's bottom-right cell under the minimap's top-left cell.
        view.state.offset = (
            rect.x + rect.width - 1 - u32::from(map.x - view.state.mouse_graph.x),
            rect.y + rect.height - 1 - u32::from(map.y - view.state.mouse_graph.y),
        );
        view.state.selected = (selected + 1) % view.root.nodes().len();
        view.state.reveal_selected = false;
        render(&mut view, &mut terminal);
        assert!(view.state.mouse_overlays.contains(&map));
        let previous = view.state.selected;
        let offset = view.state.offset;
        let click = mouse(MouseEventKind::Down(MouseButton::Left), map.x, map.y);
        let wheel = mouse(MouseEventKind::ScrollDown, map.x, map.y);
        view.handle_mouse(click);
        view.handle_mouse(wheel);
        assert_eq!(view.state.selected, previous);
        assert_eq!(view.state.offset, offset);

        view.state.minimap_hidden = true;
        render(&mut view, &mut terminal);
        assert!(!view.state.mouse_overlays.contains(&map));
        view.handle_mouse(click);
        assert_eq!(view.state.selected, selected);
        view.handle_mouse(wheel);
        assert_eq!(view.state.offset, (offset.0, offset.1 + 2));
    }

    #[test]
    fn mouse_selects_clipped_inline_node_and_syncs_history_scope() {
        let mut view = ObservationView::new(&scope_fixture()).unwrap();
        view.expand_all_bodies();
        let selected = view
            .root
            .display_index_for_scoped_node(&["second".into()], "target")
            .unwrap();
        let rect = view.root.nodes()[selected].rect;
        // Nonzero viewport origin plus header/warning rows; node is clipped at left/top.
        view.state.mouse_graph = Rect::new(7, 5, 30, 10);
        view.state.offset = (rect.x + 1, rect.y + 1);
        view.state.details_offset = 20;
        view.state.pass_offsets.insert(vec!["second".into()], 3);
        view.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 7, 5));
        assert_eq!(view.state.selected, selected);
        assert_eq!(view.state.path, ["second"]);
        assert_eq!(view.state.pass_offset, 3);
        assert_eq!(view.state.details_offset, 0);
        assert_eq!(view.state.offset, (rect.x + 1, rect.y + 1));
        assert!(!view.state.reveal_selected);
    }

    #[test]
    fn mouse_selects_collapsed_cluster_without_changing_folding() {
        let mut description = parallel_fixture(3);
        description.version = WorkflowDescriptionVersion::V2026_11_11;
        description.clusters = vec![ClusterDescription {
            label: "Parallel work".into(),
            annotation: "Independent tasks.".into(),
            nodes: vec!["parallel-0".into(), "parallel-1".into()],
            collapsed: true,
        }];
        let mut view = ObservationView::new(&description).unwrap();
        let cluster = view.root.display_index_for_cluster(0).unwrap();
        let rect = view.root.nodes()[cluster].rect;
        view.state.selected = view.root.display_index_for_node_id("parallel-2").unwrap();
        view.state.mouse_graph = Rect::new(5, 3, 80, 30);
        view.state.offset = (rect.x, rect.y);
        view.state.path = vec!["stale".into()];
        view.state.details_offset = 7;
        view.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 5, 3));
        assert_eq!(view.state.selected, cluster);
        assert!(view.state.path.is_empty());
        assert_eq!(view.state.details_offset, 0);
        assert_eq!(view.state.offset, (rect.x, rect.y));
        assert!(view.root.is_collapsed_cluster(view.state.selected));
        assert!(view.root.clusters()[0].collapsed);
        assert_eq!(view.collapsed[&Vec::new()], BTreeSet::from([0]));
    }

    #[test]
    fn mouse_respects_node_edges_canvas_bounds_and_overlays() {
        let mut view = ObservationView::new(&scope_fixture()).unwrap();
        view.expand_all_bodies();
        let selected = view
            .root
            .display_index_for_scoped_node(&["second".into()], "target")
            .unwrap();
        let rect = view.root.nodes()[selected].rect;
        view.state.mouse_graph = Rect::new(7, 5, 100, 40);
        view.state.offset = (rect.x, rect.y);
        let click = |x, y| mouse(MouseEventKind::Down(MouseButton::Left), x, y);
        for (x, y) in [
            (6, 5),
            (7, 4),
            (107, 5),
            (7, 45),
            (7 + rect.width as u16, 5),
            (7, 5 + rect.height as u16),
        ] {
            view.handle_mouse(click(x, y));
            assert_ne!(view.state.selected, selected);
        }
        view.state.mouse_overlays = vec![Rect::new(7, 5, 10, 5)];
        view.handle_mouse(click(7, 5));
        assert_ne!(view.state.selected, selected);
        view.state.mouse_overlays.clear();
        view.state.help_visible = true;
        view.handle_mouse(click(7, 5));
        assert_ne!(view.state.selected, selected);
        view.state.help_visible = false;
        view.state.traces.visible = true;
        view.handle_mouse(click(7, 5));
        assert_ne!(view.state.selected, selected);
        view.state.traces.visible = false;
        view.handle_mouse(click(7 + rect.width as u16 - 1, 5 + rect.height as u16 - 1));
        assert_eq!(view.state.selected, selected);
    }

    #[test]
    fn mouse_wheel_pans_only_canvas_and_saturates() {
        let mut view = ObservationView::new(&scope_fixture()).unwrap();
        view.state.mouse_graph = Rect::new(3, 2, 30, 10);
        for kind in [MouseEventKind::ScrollUp, MouseEventKind::ScrollLeft] {
            view.handle_mouse(mouse(kind, 3, 2));
        }
        assert_eq!(view.state.offset, (0, 0));
        view.handle_mouse(mouse(MouseEventKind::ScrollDown, 3, 2));
        view.handle_mouse(mouse(MouseEventKind::ScrollRight, 3, 2));
        assert_eq!(view.state.offset, (4, 2));
        for (x, y) in [(3, 1), (33, 2), (3, 12)] {
            view.handle_mouse(mouse(MouseEventKind::ScrollDown, x, y));
        }
        assert_eq!(view.state.offset, (4, 2));
        view.state.offset = (u32::MAX, u32::MAX);
        view.handle_mouse(mouse(MouseEventKind::ScrollDown, 3, 2));
        view.handle_mouse(mouse(MouseEventKind::ScrollRight, 3, 2));
        assert_eq!(view.state.offset, (u32::MAX, u32::MAX));
    }

    #[test]
    fn terminal_screen_setup_and_cleanup_include_mouse_capture() {
        let mut setup = Vec::new();
        enter_screen(&mut setup).unwrap();
        let mut expected = Vec::new();
        execute!(expected, EnterAlternateScreen, Hide, EnableMouseCapture).unwrap();
        assert_eq!(setup, expected);
        let mut cleanup = Vec::new();
        restore_screen(&mut cleanup);
        expected.clear();
        execute!(expected, DisableMouseCapture, Show, LeaveAlternateScreen).unwrap();
        assert_eq!(cleanup, expected);

        struct FailOnce {
            writes: usize,
            bytes: Vec<u8>,
        }
        impl Write for FailOnce {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                if self.writes == 1 {
                    return Err(io::Error::other("test write failure"));
                }
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        // A partial restore still attempts every remaining terminal reset.
        let mut failing = FailOnce {
            writes: 0,
            bytes: Vec::new(),
        };
        restore_screen(&mut failing);
        expected.clear();
        execute!(expected, Show, LeaveAlternateScreen).unwrap();
        assert_eq!(failing.bytes, expected);
    }

    #[test]
    fn scrolling_reveals_nodes_with_minimal_movement_and_handles_small_viewports() {
        let node = GraphRect {
            x: 40,
            y: 20,
            width: 24,
            height: 4,
        };
        assert_eq!(scroll_into_view((0, 0), node, (50, 22)), (14, 2));
        assert_eq!(scroll_into_view((14, 2), node, (50, 22)), (14, 2));
        assert_eq!(scroll_into_view((60, 30), node, (50, 22)), (40, 20));
        assert_eq!(scroll_into_view((0, 0), node, (10, 2)), (40, 20));
        assert_eq!(scroll_into_view((14, 2), node, (0, 0)), (14, 2));
    }

    #[test]
    fn navigation_reveals_selection_but_redraws_preserve_manual_panning() {
        let description = scope_fixture();
        let snapshot = crate::state::SessionState::new(description.clone(), RunId::new())
            .unwrap()
            .snapshot();
        let mut view = ObservationView::new(&description).unwrap();
        let traces = TraceSnapshot::default();
        let logs = LogSnapshot::default();
        let area = Rect::new(5, 3, 26, 6);
        view.state.reveal(&view.root, area);
        for key in [
            KeyCode::Tab,
            KeyCode::BackTab,
            KeyCode::Char('k'),
            KeyCode::Char('j'),
        ] {
            view.state.offset = (1000, 1000);
            view.handle_navigation(key, &snapshot, &traces, &logs);
            view.state.reveal(&view.root, area);
            let rect = view.root.nodes()[view.state.selected].rect;
            assert!(view.state.offset.0 <= rect.x);
            assert!(view.state.offset.1 <= rect.y);
            assert!(
                view.state.offset.0 + u32::from(area.width)
                    >= rect.x + rect.width.min(u32::from(area.width))
            );
            assert!(
                view.state.offset.1 + u32::from(area.height)
                    >= rect.y + rect.height.min(u32::from(area.height))
            );
        }
        view.handle_navigation(KeyCode::Right, &snapshot, &traces, &logs);
        let panned = view.state.offset;
        view.state.reveal(&view.root, area);
        assert_eq!(view.state.offset, panned);
        view.state.reveal(&view.root, Rect::new(0, 0, 10, 2));
        let rect = view.root.nodes()[view.state.selected].rect;
        assert_eq!(view.state.offset, (rect.x, rect.y));
    }

    #[test]
    fn new_events_follow_visible_nodes_without_overriding_manual_selection_on_redraw() {
        let description = scope_fixture();
        let mut snapshot = crate::state::SessionState::new(description.clone(), RunId::new())
            .unwrap()
            .snapshot();
        let mut view = ObservationView::new(&description).unwrap();
        assert_eq!(
            view.root
                .body_display(view.root.display_index_for_node_id("second").unwrap()),
            Some(BodyDisplay::Hidden)
        );
        snapshot.latest_node_event = Some(crate::state::NodeEventFocus {
            sequence: Count::try_from(2).unwrap(),
            node: mf_telemetry::event::NodeIdentity {
                id: "target".into(),
                kind: "fixture.task".into(),
                path: vec![LoopPathEntry::Loop {
                    loop_id: "second".into(),
                    index: Count::ZERO,
                }],
            },
        });
        view.state.follow_latest(&snapshot, &view.root);
        assert_eq!(view.root.nodes()[view.state.selected].id, "second");
        assert!(view.state.reveal_selected);
        view.state.selected = 0;
        view.state.reveal_selected = false;
        view.state.follow_latest(&snapshot, &view.root);
        assert_eq!(view.state.selected, 0);
        assert!(!view.state.reveal_selected);

        view.set_body_state(&["second".into()], BodyDisplay::Expanded)
            .unwrap();
        snapshot.latest_node_event.as_mut().unwrap().sequence = Count::try_from(3).unwrap();
        view.state.follow_latest(&snapshot, &view.root);
        assert_eq!(view.root.nodes()[view.state.selected].id, "target");
        assert_eq!(view.state.path, ["second"]);
        view.state.pass_offset = 1;
        let selected = view.state.selected;
        snapshot.latest_node_event.as_mut().unwrap().sequence = Count::try_from(4).unwrap();
        view.state.follow_latest(&snapshot, &view.root);
        assert_eq!(view.state.selected, selected);
        view.state.pass_offset = 0;
        view.set_body_state(&["first".into()], BodyDisplay::Expanded)
            .unwrap();
        snapshot.latest_node_event.as_mut().unwrap().sequence = Count::try_from(5).unwrap();
        snapshot.latest_node_event.as_mut().unwrap().node.path[0] = LoopPathEntry::Loop {
            loop_id: "first".into(),
            index: Count::ZERO,
        };
        view.state.follow_latest(&snapshot, &view.root);
        assert_eq!(view.root.nodes()[view.state.selected].id, "target");
        assert_eq!(view.state.path, ["first"]);
    }

    #[test]
    fn default_view_folds_unrouted_bodies_and_expanded_bodies_follow_live_children_and_pips() {
        use mf_telemetry::event::{NodeIdentity, Outcome};
        let mut description = scope_fixture();
        description.nodes.push(NodeDescription {
            id: "completed".into(),
            kind: "fixture.task".into(),
        });
        description.execution_order.insert(0, "completed".into());
        description.nodes.reverse();
        for body in &mut description.loop_bodies {
            body.nodes.reverse();
        }
        let run = RunId::new();
        let mut session = crate::state::SessionState::new(description.clone(), run).unwrap();
        let mut sequence = 0;
        let mut apply = |event| {
            sequence += 1;
            session
                .apply(LifecycleEvent {
                    workflow_id: description.workflow_id.clone(),
                    run_id: run,
                    sequence: Count::try_from(sequence).unwrap(),
                    event,
                })
                .unwrap();
        };
        let completed = NodeIdentity {
            id: "completed".into(),
            kind: "fixture.task".into(),
            path: Vec::new(),
        };
        apply(LifecycleKind::WorkflowStarted {
            elapsed_ns: Count::ZERO,
        });
        apply(LifecycleKind::NodeStarted {
            node: completed.clone(),
            position: Count::ZERO,
            elapsed_ns: Count::ZERO,
            selected_inputs: Vec::new(),
        });
        apply(LifecycleKind::NodeFinished {
            node: completed,
            position: Count::ZERO,
            elapsed_ns: Count::ZERO,
            duration_ns: Some(Count::ZERO),
            outcome: Outcome::Succeeded,
            produced_ports: Vec::new(),
            skipped_ports: Vec::new(),
            failure: None,
            loop_summary: None,
        });
        for (position, id) in ["first", "second"].into_iter().enumerate() {
            apply(LifecycleKind::NodeStarted {
                node: NodeIdentity {
                    id: id.into(),
                    kind: "loop.run".into(),
                    path: Vec::new(),
                },
                position: Count::try_from(position as i64 + 1).unwrap(),
                elapsed_ns: Count::ZERO,
                selected_inputs: Vec::new(),
            });
            let path = vec![LoopPathEntry::Loop {
                loop_id: id.into(),
                index: Count::ZERO,
            }];
            apply(LifecycleKind::LoopPassStarted {
                path: path.clone(),
                elapsed_ns: Count::ZERO,
            });
            apply(LifecycleKind::NodeStarted {
                node: NodeIdentity {
                    id: "source".into(),
                    kind: "fixture.task".into(),
                    path,
                },
                position: Count::try_from(1).unwrap(),
                elapsed_ns: Count::ZERO,
                selected_inputs: Vec::new(),
            });
        }
        let snapshot = session.snapshot();
        let mut view = ObservationView::new(&description).unwrap();
        assert_eq!(view.root.nodes().len(), 3);
        assert_eq!(view.execution.nodes().len(), 3);
        view.state.follow_latest(&snapshot, &view.root);
        assert_eq!(view.root.nodes()[view.state.selected].id, "second");
        let default_chat = render_chat_execution(&view, &snapshot);
        assert!(
            default_chat.contains(" Running: first / source "),
            "{default_chat}"
        );
        assert!(
            default_chat.contains(" Running: second / source "),
            "{default_chat}"
        );
        view.expand_all_bodies();
        view.state.latest_node_sequence = None;
        assert_eq!(view.root.nodes().len(), 9);
        let first = view
            .root
            .display_index_for_scoped_node(&["first".into()], "source")
            .unwrap();
        let second = view
            .root
            .display_index_for_scoped_node(&["second".into()], "source")
            .unwrap();
        view.state.offset = (1000, 1000);
        view.state.follow_latest(&snapshot, &view.root);
        assert_eq!(view.state.selected, second);
        assert_eq!(view.state.path, ["second"]);
        view.state.reveal(&view.root, Rect::new(0, 0, 48, 12));
        let rect = view.root.nodes()[second].rect;
        assert!(view.state.offset.0 <= rect.x && view.state.offset.0 + 48 >= rect.x + rect.width);
        assert!(view.state.offset.1 <= rect.y && view.state.offset.1 + 12 >= rect.y + rect.height);
        let observations =
            inline_observations(&view.root, &description, &snapshot, &BTreeMap::new());
        let completed = view
            .root
            .display_index_for_scoped_node(&[], "completed")
            .unwrap();
        assert_eq!(
            observations[view.root.sources(completed)[0]].status,
            NodeStatus::Succeeded
        );
        for id in ["first", "second"] {
            let owner = view.root.display_index_for_scoped_node(&[], id).unwrap();
            assert!(view.root.is_expanded_body(owner));
            assert_eq!(
                observations[view.root.sources(owner)[0]].status,
                NodeStatus::Running
            );
        }
        assert_eq!(
            running_display_nodes(&view.root, &observations),
            vec![first, second]
        );
        let receiver = LoopbackReceiver::bind(description.clone(), run).unwrap();
        let reader = receiver.reader();
        let selected = view.state.selected;
        let offset = view.state.offset;
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(128, 64)).unwrap();
        terminal
            .draw(|frame| {
                draw_parallel_pips(
                    frame,
                    frame.area(),
                    &view.root,
                    &observations,
                    &reader,
                    1_000_000_000,
                    execution_pips(&view.root, &observations, &description, &snapshot),
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let text = (0..64)
            .map(|y| {
                (0..128)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(text.matches(" Running: ").count(), 2, "{text}");
        assert!(text.contains(" Running: first / source "), "{text}");
        assert!(text.contains(" Running: second / source "), "{text}");
        for (display, area) in [first, second]
            .into_iter()
            .zip(parallel_pip_areas(2, Rect::new(0, 0, 128, 64)).0)
        {
            let inner = Block::default().borders(Borders::ALL).inner(area);
            let rect = view.root.nodes()[display].rect;
            let offset = centered_offset(rect, (inner.width, inner.height));
            let x = inner.x + (rect.x + 1 - offset.0) as u16;
            let y = inner.y + (rect.y + 1 - offset.1) as u16;
            assert!(
                buffer[(x, y)]
                    .modifier
                    .contains(ratatui::style::Modifier::REVERSED)
            );
        }
        assert_eq!(view.state.selected, selected);
        assert_eq!(view.state.offset, offset);
        let mut compact = snapshot.clone();
        for pass in &mut compact.loop_passes {
            pass.nodes.clear();
            pass.compact_statuses = vec![
                Some(NodeStatus::Succeeded),
                Some(NodeStatus::Running),
                Some(NodeStatus::Pending),
            ];
        }
        let compact_observations =
            inline_observations(&view.root, &description, &compact, &BTreeMap::new());
        assert_eq!(
            running_display_nodes(&view.root, &compact_observations),
            vec![first, second]
        );
        view.set_body_state(&["second".into()], BodyDisplay::Hidden)
            .unwrap();
        let observations =
            inline_observations(&view.root, &description, &snapshot, &BTreeMap::new());
        let owner = view
            .root
            .display_index_for_scoped_node(&[], "second")
            .unwrap();
        assert_eq!(
            running_display_nodes(&view.root, &observations),
            vec![owner, first]
        );
    }

    #[test]
    fn nested_inline_history_matches_parent_pass_and_stream_invocation() {
        use crate::state::{StreamInvocationObservation, StreamSnapshot};
        use mf_telemetry::stream::{StreamIdentity, StreamTrigger};
        let mut description = scope_fixture();
        description.version = WorkflowDescriptionVersion::V2026_10_23;
        description.execution = Some(ExecutionDescription {
            mode: ExecutionMode::Single,
        });
        description.loop_bodies[0].nodes.push(NodeDescription {
            id: "nested".into(),
            kind: "workflow.call".into(),
        });
        description.loop_bodies[0]
            .execution_order
            .push("nested".into());
        let mut nested = description.loop_bodies[1].clone();
        nested.path = vec!["first".into(), "nested".into()];
        nested.source = None;
        nested.state_outputs.clear();
        nested.nodes.remove(0);
        nested.execution_order.remove(0);
        description.loop_bodies.push(nested);
        let mut snapshot = crate::state::SessionState::new(description.clone(), RunId::new())
            .unwrap()
            .snapshot();
        let outer = |index| {
            vec![LoopPathEntry::Loop {
                loop_id: "first".into(),
                index: Count::try_from(index).unwrap(),
            }]
        };
        let inner = |index| {
            let mut path = outer(index);
            path.push(LoopPathEntry::Call {
                call_id: "nested".into(),
            });
            path
        };
        let pass = |path, owner, status| {
            let mut source = NodeObservation::pending("source", "fixture.task");
            source.status = status;
            LoopPassObservation {
                path,
                nodes: vec![source],
                started: true,
                outcome: None,
                interrupted: false,
                stream_invocation: Some(owner),
                compact_statuses: Vec::new(),
            }
        };
        snapshot.loop_passes = vec![
            pass(outer(0), 10, NodeStatus::Succeeded),
            pass(inner(0), 11, NodeStatus::Failed),
            pass(outer(1), 20, NodeStatus::Running),
            pass(inner(1), 21, NodeStatus::Succeeded),
        ];
        snapshot.stream = Some(StreamSnapshot {
            invocations: [(11, 10, 0), (21, 20, 1)]
                .map(|(owner, parent, index)| StreamInvocationObservation {
                    identity: StreamIdentity {
                        invocation: owner,
                        parent: Some(parent),
                        trigger: StreamTrigger::Startup,
                        message: None,
                    },
                    path: outer(index),
                    node: NodeObservation::pending("nested", "workflow.call"),
                    loop_summary: None,
                    completed_passes: 0,
                    active_pass: None,
                })
                .to_vec(),
            ..Default::default()
        });
        let mut view = ObservationView::new(&description).unwrap();
        view.expand_all_bodies();
        let selected = view
            .root
            .display_index_for_scoped_node(&["first".into()], "source")
            .unwrap();
        view.state.selected = selected;
        view.state.sync_scope(&view.root);
        let traces = TraceSnapshot::default();
        let logs = LogSnapshot::default();
        view.handle_navigation(KeyCode::Char('['), &snapshot, &traces, &logs);
        let nested = view
            .root
            .display_index_for_scoped_node(&["first".into(), "nested".into()], "source")
            .unwrap();
        view.state.selected = nested;
        view.state.sync_scope(&view.root);
        assert_eq!(
            view.state.pass(&snapshot).unwrap().stream_invocation,
            Some(11)
        );
        let nodes = inline_observations(
            &view.root,
            &description,
            &snapshot,
            &view.state.history_offsets(),
        );
        assert_eq!(
            nodes[view.root.sources(selected)[0]].status,
            NodeStatus::Succeeded
        );
        assert_eq!(
            nodes[view.root.sources(nested)[0]].status,
            NodeStatus::Failed
        );
        let sibling = view
            .root
            .display_index_for_scoped_node(&["second".into()], "source")
            .unwrap();
        assert_eq!(
            nodes[view.root.sources(sibling)[0]].status,
            NodeStatus::Pending
        );
        let mut running = nodes.clone();
        let first = view
            .root
            .display_index_for_scoped_node(&[], "first")
            .unwrap();
        let second = view
            .root
            .display_index_for_scoped_node(&[], "second")
            .unwrap();
        let call = view
            .root
            .display_index_for_scoped_node(&["first".into()], "nested")
            .unwrap();
        for display in [first, second, call, nested] {
            running[view.root.sources(display)[0]].status = NodeStatus::Running;
        }
        assert_eq!(
            running_display_nodes(&view.root, &running),
            vec![second, nested]
        );
        snapshot.latest_node_event = Some(crate::state::NodeEventFocus {
            sequence: Count::try_from(10).unwrap(),
            node: mf_telemetry::event::NodeIdentity {
                id: "target".into(),
                kind: "fixture.task".into(),
                path: inner(1),
            },
        });
        view.state.follow_latest(&snapshot, &view.root);
        assert_eq!(view.state.selected, nested);
        view.state.selected = selected;
        view.state.sync_scope(&view.root);
        view.handle_navigation(KeyCode::Char(']'), &snapshot, &traces, &logs);
        let nodes = inline_observations(
            &view.root,
            &description,
            &snapshot,
            &view.state.history_offsets(),
        );
        assert_eq!(
            nodes[view.root.sources(selected)[0]].status,
            NodeStatus::Running
        );
        assert_eq!(
            nodes[view.root.sources(nested)[0]].status,
            NodeStatus::Succeeded
        );
        view.state.selected = nested;
        view.state.sync_scope(&view.root);
        view.state.details_visible = true;
        view.handle_navigation(KeyCode::Esc, &snapshot, &traces, &logs);
        assert!(!view.state.details_visible);
        assert!(
            view.root.is_expanded_body(
                view.root
                    .display_index_for_scoped_node(&["first".into()], "nested")
                    .unwrap()
            )
        );
        view.handle_navigation(KeyCode::Esc, &snapshot, &traces, &logs);
        assert_eq!(view.root.nodes()[view.state.selected].id, "nested");
        assert_eq!(view.state.path, ["first"]);
        assert!(
            view.root
                .display_index_for_scoped_node(&["first".into(), "nested".into()], "source")
                .is_none()
        );
        assert!(
            view.root
                .display_index_for_scoped_node(&["second".into()], "source")
                .is_some()
        );
        assert_eq!(view.execution.nodes().len(), description.nodes.len());
        assert!(view.dismiss_overlay());
        assert!(!view.dismiss_overlay());
    }

    #[test]
    fn incomplete_invocations_remain_visible_in_node_and_workflow_details() {
        use crate::state::{NodeStatus, StreamInvocationObservation, StreamSnapshot};
        use mf_telemetry::stream::{StreamIdentity, StreamTrigger};

        let mut snapshot = crate::state::SessionState::new(scope_fixture(), RunId::new())
            .unwrap()
            .snapshot();
        let node = &mut snapshot.nodes[0];
        node.status = NodeStatus::Interrupted;
        node.possibly_missing_events = true;
        node.last_known = Some(NodeStatus::Running);
        snapshot.stream = Some(StreamSnapshot {
            invocations: vec![StreamInvocationObservation {
                identity: StreamIdentity {
                    invocation: 1,
                    trigger: StreamTrigger::Startup,
                    message: None,
                    parent: None,
                },
                path: vec![],
                node: node.clone(),
                loop_summary: None,
                completed_passes: 0,
                active_pass: None,
            }],
            ..Default::default()
        });
        snapshot.lifecycle.unverified_retransmissions = 1;
        let capture = CaptureView {
            stdout_open: false,
            stderr_open: false,
            stderr_tail: String::new(),
            stderr_dropped: 0,
            error: None,
        };
        let text = details_text(snapshot.nodes.first(), None, &snapshot, &capture, "");
        assert!(text.contains("Retransmissions outside verification coverage: 1"));
        assert!(text.contains("Status: Interrupted"));
        assert!(text.contains("Node observation may be incomplete"));
        assert!(text.contains("Unresolved invocation outcomes: 1"));

        let text = details_text(None, None, &snapshot, &capture, "");
        assert!(!text.contains("Node observation may be incomplete"));
        assert!(text.contains("Unresolved invocation outcomes: 1"));

        snapshot.stream = None;
        let text = details_text(None, None, &snapshot, &capture, "");
        assert!(text.contains("Retransmissions outside verification coverage: 1"));
    }

    #[test]
    fn observation_elapsed_stops_after_process_completion() {
        let mut command = Command::new("sh");
        command.args(["-c", "exit 0"]);
        let mut run = LocalRun::start(command, scope_fixture(), RunId::new(), 1024).unwrap();
        let observation = run.observation();
        let elapsed = observation.elapsed();
        thread::sleep(Duration::from_millis(10));
        assert!(observation.elapsed() > elapsed);

        let outcome = (0..500).find_map(|_| {
            thread::sleep(Duration::from_millis(10));
            run.poll().unwrap()
        });
        assert!(outcome.is_some(), "process did not finish");
        let elapsed = observation.elapsed();
        thread::sleep(Duration::from_millis(20));
        assert_eq!(observation.elapsed(), elapsed);
    }

    #[test]
    fn inline_bodies_preserve_parent_nodes_folding_and_connection_viewports() {
        let description = scope_fixture();
        let snapshot = crate::state::SessionState::new(description.clone(), RunId::new())
            .unwrap()
            .snapshot();
        let mut view = ObservationView::new(&description).unwrap();
        let traces = TraceSnapshot::default();
        let logs = LogSnapshot::default();
        assert_eq!(view.root.nodes().len(), 2);
        assert_eq!(view.execution.nodes().len(), 2);
        view.state.selected = 1;
        view.state.offset = (12, 8);
        view.handle_navigation(KeyCode::Char('l'), &snapshot, &traces, &logs);
        assert!(view.state.path.is_empty());
        assert_eq!(view.root.nodes().len(), 5);
        assert!(view.root.is_expanded_body(1));
        assert_eq!(view.execution.nodes().len(), 2);
        let child = view
            .root
            .display_index_for_scoped_node(&["second".into()], "target")
            .unwrap();
        view.state.selected = child;
        view.state.sync_scope(&view.root);
        view.state.offset = (7, 9);
        for _ in 0..3 {
            view.handle_navigation(KeyCode::Char('e'), &snapshot, &traces, &logs);
            assert_eq!(view.root.nodes().len(), 5);
            assert_eq!(view.state.selected, child);
        }
        assert_eq!(view.state.offset, (7, 9));
        view.handle_navigation(KeyCode::Char('h'), &snapshot, &traces, &logs);
        assert!(view.state.path.is_empty());
        assert_eq!(view.root.nodes().len(), 2);
        assert_eq!(view.state.selected, 1);
        view.handle_navigation(KeyCode::Char('c'), &snapshot, &traces, &logs);
        assert_eq!(view.root.nodes().len(), 5);
        view.handle_navigation(KeyCode::Char('c'), &snapshot, &traces, &logs);
        assert_eq!(view.root.nodes().len(), 2);
        assert_eq!(view.viewports.len(), 3);
        view.state.traces.visible = true;
        let mode = view.root.connection_view();
        view.handle_navigation(KeyCode::Char('e'), &snapshot, &traces, &logs);
        assert_eq!(view.root.connection_view(), mode);
    }

    #[test]
    fn transitive_summary_and_details_preserve_hidden_loop_body_bindings() {
        let mut description = scope_fixture();
        let body = &mut description.loop_bodies[0];
        for target in ["source", "target"] {
            body.data_edges.push(mf_telemetry::description::DataEdge {
                exclusive: false,
                from_node: "%loop".into(),
                from_output: "value".into(),
                to_node: target.into(),
                to_input: "direct".into(),
            });
        }
        body.control_edges
            .push(mf_telemetry::description::ControlEdge {
                from_node: "source".into(),
                from_output: "ready".into(),
                to_node: "target".into(),
            });
        let path = vec!["first".into()];
        let layout =
            GraphLayout::from_body_with_view(&description, &path, ConnectionView::Execution)
                .unwrap();
        assert_eq!(
            connection_summary(&layout),
            "Execution: 1 data mappings hidden | 1 transitive dependencies hidden"
        );
        let node = NodeObservation::pending("target", "fixture.task");
        let details = binding_details(&description, &path, Some(&node));
        assert!(details.contains("%loop.value"));
        assert!(details.contains("source.value"));
        assert!(details.contains("source.ready"));
    }

    #[test]
    fn binding_details_explain_hidden_references_and_do_not_guess_selection() {
        let mut description = scope_fixture();
        description.nodes = vec![
            NodeDescription {
                id: "source".into(),
                kind: "fixture.task".into(),
            },
            NodeDescription {
                id: "target".into(),
                kind: "fixture.task".into(),
            },
        ];
        description.execution_order = vec!["source".into(), "target".into()];
        description.loop_bodies.clear();
        description.data_edges = ["first", "second"]
            .map(|port| mf_telemetry::description::DataEdge {
                exclusive: true,
                from_node: "source".into(),
                from_output: port.into(),
                to_node: "target".into(),
                to_input: "input".into(),
            })
            .to_vec();
        let layout = GraphLayout::with_view(&description, ConnectionView::Execution).unwrap();
        assert_eq!(connection_summary(&layout), "Connections: Execution");
        assert_eq!(layout.edges().len(), 1);
        assert_eq!(layout.edges()[0].members.len(), 2);
        let mut node = NodeObservation::pending("target", "fixture.task");
        let text = binding_details(&description, &[], Some(&node));
        assert!(text.contains("input [exclusive]"));
        assert!(text.contains("source.first"));
        assert!(text.contains("source.second"));
        assert!(text.contains("selected: unknown"));
        node.input_selections
            .push(mf_telemetry::event::InputSelection {
                input: "input".into(),
                source_node: "source".into(),
                source_output: "second".into(),
            });
        assert!(
            binding_details(&description, &[], Some(&node)).contains("selected: source.second")
        );
        node.possibly_missing_events = true;
        assert!(binding_details(&description, &[], Some(&node)).contains("selected: unknown"));
        node.possibly_missing_events = false;
        node.input_selections.clear();
        node.skip_causes = ["first", "second"]
            .map(|port| mf_telemetry::event::SkipCause::Output {
                source_node: "source".into(),
                source_output: port.into(),
            })
            .to_vec();
        assert!(
            binding_details(&description, &[], Some(&node))
                .contains("none (all candidates skipped)")
        );
        let source = NodeObservation::pending("source", "fixture.task");
        assert!(
            binding_details(&description, &[], Some(&source)).contains("target.input [exclusive]")
        );
    }

    #[test]
    fn iteration_bodies_are_static_and_cannot_be_used_as_loop_lifecycle_paths() {
        let mut description = scope_fixture();
        description.loop_bodies[0].nodes[1].kind = "builtin.iteration_input".into();
        assert!(!is_static_body(&description, &["first".into()]));
        description.version = WorkflowDescriptionVersion::V2026_10_19;
        description.execution = Some(mf_telemetry::description::ExecutionDescription {
            mode: mf_telemetry::description::ExecutionMode::Single,
        });
        description.nodes[0].kind = "foreign.iterator".into();
        description.loop_bodies[0].source = Some("renamed-input".into());
        description.loop_bodies[0].state_outputs.clear();
        description.loop_bodies[0].nodes[0].id = "renamed-input".into();
        description.loop_bodies[0].nodes[0].kind = "fixture.scope-input".into();
        description.loop_bodies[0].execution_order[0] = "renamed-input".into();
        description.validate().unwrap();
        let path = vec!["first".into()];
        assert!(description.body(&path).is_some());
        assert!(description.loop_body(&path).is_none());
        assert!(is_static_body(&description, &path));
        let snapshot = crate::state::SessionState::new(description.clone(), RunId::new())
            .unwrap()
            .snapshot();
        let mut view = ObservationView::new(&description).unwrap();
        view.handle_navigation(
            KeyCode::Char('l'),
            &snapshot,
            &TraceSnapshot::default(),
            &LogSnapshot::default(),
        );
        assert!(view.state.path.is_empty());
        let nodes = inline_observations(&view.root, &description, &snapshot, &BTreeMap::new());
        assert!(
            nodes
                .iter()
                .enumerate()
                .filter(|(source, _)| view.root.source_path(*source) == path)
                .all(|(_, node)| node.status == NodeStatus::Unknown)
        );
        let event = LifecycleEvent {
            workflow_id: description.workflow_id.clone(),
            run_id: RunId::new(),
            sequence: Count::try_from(2).unwrap(),
            event: LifecycleKind::LoopPassStarted {
                path: vec![LoopPathEntry::Loop {
                    loop_id: "first".into(),
                    index: Count::ZERO,
                }],
                elapsed_ns: Count::ZERO,
            },
        };
        assert!(event.validate_for(&description).is_err());
    }

    fn source_runner(directory: &Path, resource: Option<StdinRequirement>) -> PathBuf {
        use std::{fs, os::unix::fs::PermissionsExt};
        let runner = directory.join("runner");
        let definition = serde_json::json!({"version":"2026-10-03", "dependencies":{},
            "execution":{},
            "nodes":[{"id":"source/id", "kind":"third-party.dynamic_source"}]});
        let mut stdin = serde_json::Map::new();
        if let Some(resource) = resource {
            stdin.insert("source/id".into(), serde_json::json!(resource));
        }
        let manifest = mf_runtime::WorkflowManifest::from_graph(
            &(mf_runtime::CompiledGraph {
                definition: serde_json::from_value(definition).unwrap(),
                execution_order: vec!["source/id".into()],
                relations: Default::default(),
                children: Default::default(),
            }),
            serde_json::from_value(serde_json::json!({
                "inputs":{"source/id":{"path":{"type":"string", "required":true}}}, "stdin":stdin
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            &runner,
            crate::test_support::elf(Some(&manifest.to_bytes().unwrap()), 1),
        )
        .unwrap();
        fs::set_permissions(&runner, fs::Permissions::from_mode(0o600)).unwrap();
        runner
    }

    fn valid_options() -> RunOptions {
        RunOptions {
            inputs: Some(r#"{"source/id.path":"data.txt"}"#.into()),
            ..Default::default()
        }
    }

    #[test]
    fn details_window_wraps_cell_width_and_reaches_rows_beyond_u16() {
        let text = (0..70_000)
            .map(|index| format!("connection-{index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (window, offset) = details_window(&text, 40, 4, 69_999);
        assert_eq!(offset, 69_996);
        assert!(window.contains("connection-69999"));
        let (window, offset) = details_window("wide-🦀-end", 6, 3, 0);
        assert_eq!(offset, 0);
        for line in window.lines() {
            assert!(ratatui::text::Span::raw(line).width() <= 6);
        }
        assert!(window.contains('🦀'));
        assert_eq!(details_window("text", 0, 4, 10), (String::new(), 0));
    }

    #[test]
    fn short_details_pages_preserve_the_complete_cluster_annotation() {
        let description = scope_fixture();
        let layout = GraphLayout::new(&description).unwrap();
        let session = crate::state::SessionState::new(description, RunId::new()).unwrap();
        let cluster = GraphCluster {
            label: "Read and validate the complete configuration".into(),
            annotation: "Read every configuration field.\n\tPreserve a\u{301} and 🦀 across narrow pages.\nFinish with the complete annotation.".into(),
            members: vec![0],
            rect: GraphRect { x: 0, y: 0, width: 24, height: 4 },
            collapsed: true,
        };
        let text = collapsed_cluster_details(&cluster, &[0], &session.snapshot().nodes);
        assert!(text.contains("    Preserve"));
        let mut state = ViewState {
            details_visible: true,
            details_height: 2,
            ..Default::default()
        };
        let mut rows = BTreeMap::new();
        loop {
            let (page, offset) =
                details_window(&text, 12, state.details_height, state.details_offset);
            for (row, line) in page.split('\n').enumerate() {
                rows.insert(offset + row, line.to_owned());
            }
            if offset < state.details_offset {
                break;
            }
            state.handle_key(
                KeyCode::PageDown,
                &session.snapshot(),
                &layout,
                &TraceSnapshot::default(),
                &LogSnapshot::default(),
            );
        }
        assert_eq!(
            rows.into_values().collect::<String>(),
            text.replace('\n', "")
        );
        let previous_offset = state.details_offset;
        state.handle_key(
            KeyCode::PageUp,
            &session.snapshot(),
            &layout,
            &TraceSnapshot::default(),
            &LogSnapshot::default(),
        );
        assert_eq!(state.details_offset, previous_offset - state.details_height);
    }

    #[test]
    fn shortcut_help_consumes_navigation_until_dismissed() {
        let mut state = ViewState::default();
        assert!(!state.help_visible);
        assert!(state.handle_help(KeyCode::Char('?')));
        assert!(state.help_visible);
        for key in [KeyCode::Char('v'), KeyCode::Char('d'), KeyCode::Tab] {
            assert!(state.handle_help(key));
            assert!(state.help_visible);
        }
        assert!(!state.traces.visible);
        assert!(!state.details_visible);
        for close in [KeyCode::Esc, KeyCode::Enter, KeyCode::Char('q')] {
            assert!(state.handle_help(close));
            assert!(!state.help_visible);
            assert!(!state.handle_help(KeyCode::Tab));
            assert!(state.handle_help(KeyCode::Char('?')));
        }
        assert!(state.handle_help(KeyCode::Char('?')));
        assert!(!state.help_visible);
    }

    #[test]
    fn routing_warnings_are_independent_of_observation_integrity() {
        let mut description = crate::test_support::sample_manifest()
            .description()
            .unwrap();
        description.nodes = ["source", "target"]
            .into_iter()
            .map(|id| NodeDescription {
                id: id.into(),
                kind: "fixture.node".into(),
            })
            .collect();
        description.execution_order = vec!["source".into(), "target".into()];
        description
            .data_edges
            .push(mf_telemetry::description::DataEdge {
                exclusive: false,
                from_node: "source".into(),
                from_output: "value".into(),
                to_node: "target".into(),
                to_input: "input".into(),
            });
        let session = crate::state::SessionState::new(description.clone(), RunId::new()).unwrap();
        let before = session.snapshot().lifecycle.completeness;
        let layout = GraphLayout::with_routing_limits(
            &description,
            crate::graph::routing::RoutingLimits {
                max_conflict_checks: 0,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(routing_warning(&layout).contains("Connections: 1 unresolved"));
        assert!(
            layout
                .routing_details(0)
                .contains("source.value -> target.input")
        );
        assert_eq!(session.snapshot().lifecycle.completeness, before);
        let mut view = ViewState::default();
        assert!(!view.details_visible);
        view.handle_key(
            KeyCode::PageDown,
            &session.snapshot(),
            &layout,
            &TraceSnapshot::default(),
            &LogSnapshot::default(),
        );
        assert_eq!(view.details_offset, 0);
        view.handle_key(
            KeyCode::Char('d'),
            &session.snapshot(),
            &layout,
            &TraceSnapshot::default(),
            &LogSnapshot::default(),
        );
        assert!(view.details_visible);
        view.details_height = 10;
        view.handle_key(
            KeyCode::PageDown,
            &session.snapshot(),
            &layout,
            &TraceSnapshot::default(),
            &LogSnapshot::default(),
        );
        assert_eq!(view.details_offset, 10);
        view.handle_key(
            KeyCode::Tab,
            &session.snapshot(),
            &layout,
            &TraceSnapshot::default(),
            &LogSnapshot::default(),
        );
        assert_eq!(view.details_offset, 0);
    }

    #[test]
    fn preflight_validates_interfaces_and_preserves_owned_parameters() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("arguments.json");
        fs::write(&path, valid_options().inputs.unwrap()).unwrap();
        let runner = source_runner(root.path(), None);
        let prepared = prepare_launch(
            &runner,
            &RunOptions {
                inputs_file: Some(path.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        fs::remove_file(&path).unwrap();
        let private = prepared.arguments.as_ref().unwrap();
        assert_eq!(
            private.as_file().metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        let temporary_path = private.path().to_owned();
        assert_eq!(
            WorkflowArguments::from_file(private.path()).unwrap(),
            WorkflowArguments::from_json(valid_options().inputs.unwrap().as_bytes()).unwrap()
        );
        drop(prepared);
        assert!(!temporary_path.exists());
        let runner = source_runner(root.path(), None);
        for input in [
            "{}",
            r#"{"source/id.path":42}"#,
            r#"{"source/id.path":"a","source/id.path":"b"}"#,
            r#"{"source/id.path":"a","source/id.extra":null}"#,
        ] {
            assert!(
                prepare_launch(
                    &runner,
                    &RunOptions {
                        inputs: Some(input.into()),
                        ..Default::default()
                    }
                )
                .is_err()
            );
        }
        let mut options = valid_options();
        options.inputs_file = Some(path);
        assert!(prepare_launch(&runner, &options).is_err());
        options.inputs_file = None;
        options.arguments = vec!["--source/id.path=data.txt".into()];
        assert!(prepare_launch(&runner, &options).is_err());
        options.arguments.clear();
        options.inputs = Some(" ".repeat(MAX_WORKFLOW_INPUT_BYTES + 1));
        assert!(matches!(
            prepare_launch(&runner, &options),
            Err(RunError::Inputs {
                source: WorkflowInputError::TooLarge { .. }
            })
        ));
    }

    #[test]
    fn preflight_rejects_workflow_stdin() {
        let root = tempfile::tempdir().unwrap();
        let runner = source_runner(root.path(), Some(StdinRequirement::Always));
        assert!(
            prepare_launch(&runner, &valid_options())
                .err()
                .unwrap()
                .to_string()
                .contains("cannot supply workflow stdin")
        );
    }

    #[test]
    fn preflight_resolves_conditional_stdin_without_starting_a_runner() {
        let root = tempfile::tempdir().unwrap();
        let runner = source_runner(
            root.path(),
            Some(StdinRequirement::UnlessInput("path".into())),
        );
        let mut manifest = read_manifest(&runner).unwrap();
        manifest
            .descriptor
            .input_schema
            .inputs
            .get_mut("source/id")
            .unwrap()
            .get_mut("path")
            .unwrap()
            .required = false;
        std::fs::write(
            &runner,
            crate::test_support::elf(Some(&manifest.to_bytes().unwrap()), 1),
        )
        .unwrap();
        assert!(prepare_launch(&runner, &valid_options()).is_ok());
        assert!(
            prepare_launch(&runner, &RunOptions::default())
                .err()
                .unwrap()
                .to_string()
                .contains("cannot supply workflow stdin")
        );
        let binding = &mut manifest
            .descriptor
            .input_schema
            .inputs
            .get_mut("source/id")
            .unwrap()
            .get_mut("path")
            .unwrap()
            .binding;
        binding.env = Some("PATH".into());
        binding.default = Some(serde_json::json!("fallback.txt"));
        std::fs::write(
            &runner,
            crate::test_support::elf(Some(&manifest.to_bytes().unwrap()), 1),
        )
        .unwrap();
        let resolved = prepare_launch(&runner, &RunOptions::default())
            .unwrap()
            .arguments
            .unwrap();
        let args = WorkflowArguments::from_json(&std::fs::read(resolved.path()).unwrap()).unwrap();
        assert_eq!(
            args.0["source/id.path"].as_str().unwrap(),
            std::env::var("PATH").unwrap_or_else(|_| "fallback.txt".into())
        );
        let mut corrupt = std::fs::read(&runner).unwrap();
        *corrupt.last_mut().unwrap() = 0xff;
        std::fs::write(&runner, corrupt).unwrap();
        assert!(matches!(
            prepare_launch(&runner, &valid_options()),
            Err(RunError::Manifest { .. })
        ));
    }

    #[test]
    fn preflight_rejects_missing_manifest_without_starting_a_runner() {
        let root = tempfile::tempdir().unwrap();
        let runner = root.path().join("legacy");
        for bytes in [
            crate::test_support::elf(None, 0),
            crate::test_support::macho(None, 0),
        ] {
            std::fs::write(&runner, bytes).unwrap();
            assert!(matches!(
                prepare_launch(&runner, &RunOptions::default()),
                Err(RunError::Manifest {
                    source: ManifestReadError::MissingManifest
                })
            ));
        }
    }

    #[test]
    fn call_views_navigate_and_follow_child_node_identity() {
        let description: WorkflowDescription = serde_json::from_value(serde_json::json!({
            "version":"2026-10-23", "workflow_id":format!("sha256:{}", "c".repeat(64)),
            "execution":{"mode":"single"}, "nodes":[{"id":"call", "kind":"workflow.call"}],
            "execution_order":["call"], "data_edges":[], "control_edges":[],
            "loop_bodies":[{
                "path":["call"], "nodes":[{"id":"leaf", "kind":"fixture.task"}],
                "execution_order":["leaf"], "data_edges":[], "control_edges":[]
            }]
        }))
        .unwrap();
        let path = vec!["call".to_owned()];
        let run = RunId::new();
        let mut session = crate::state::SessionState::new(description.clone(), run).unwrap();
        let scope = vec![LoopPathEntry::Call {
            call_id: "call".into(),
        }];
        for (sequence, event) in [
            (
                1,
                LifecycleKind::WorkflowStarted {
                    elapsed_ns: Count::ZERO,
                },
            ),
            (
                2,
                LifecycleKind::CallStarted {
                    path: scope.clone(),
                    elapsed_ns: Count::ZERO,
                },
            ),
            (
                3,
                LifecycleKind::NodeStarted {
                    node: mf_telemetry::event::NodeIdentity {
                        id: "leaf".into(),
                        kind: "fixture.task".into(),
                        path: scope,
                    },
                    position: Count::ZERO,
                    elapsed_ns: Count::ZERO,
                    selected_inputs: vec![],
                },
            ),
        ] {
            session
                .apply(LifecycleEvent {
                    workflow_id: description.workflow_id.clone(),
                    run_id: run,
                    sequence: Count::try_from(sequence).unwrap(),
                    event,
                })
                .unwrap();
        }
        let snapshot = session.snapshot();
        let mut view = ObservationView::new(&description).unwrap();
        let traces = TraceSnapshot::default();
        let logs = LogSnapshot::default();
        view.handle_navigation(KeyCode::Char('l'), &snapshot, &traces, &logs);
        assert!(view.state.path.is_empty());
        assert_eq!(view.root.nodes().len(), 2);
        view.state.follow_latest(&snapshot, &view.root);
        assert_eq!(view.state.path, path);
        assert!(view.state.pass(&snapshot).unwrap().path[0].is_call());
        assert_eq!(view.root.nodes()[view.state.selected].id, "leaf");
        let nodes = inline_observations(
            &view.root,
            &description,
            &snapshot,
            &view.state.history_offsets(),
        );
        let source = view.root.sources(view.state.selected)[0];
        assert_eq!(nodes[source].status, NodeStatus::Running);
        view.handle_navigation(KeyCode::Char('h'), &snapshot, &traces, &logs);
        assert!(view.state.path.is_empty());
        assert_eq!(view.root.nodes().len(), 1);
    }

    #[test]
    fn named_binding_observations_keep_siblings_separate() {
        use mf_telemetry::event::{LoopPassOutcome, NodeIdentity, Outcome, ScopePathEntry};
        let description: WorkflowDescription = serde_json::from_value(serde_json::json!({
            "version":"2026-10-23", "workflow_id":format!("sha256:{}", "c".repeat(64)),
            "execution":{"mode":"single"}, "nodes":[{"id":"router", "kind":"fixture.custom_router"}],
            "execution_order":["router"], "data_edges":[], "control_edges":[],
            "loop_bodies": (["first", "second"].map(|binding| serde_json::json!({
                "path":[ScopePathEntry::binding_key("router", binding)],
                "nodes":[{"id":"leaf", "kind":"fixture.task"}],
                "execution_order":["leaf"], "data_edges":[], "control_edges":[]
            })))
        }))
        .unwrap();
        let run = RunId::new();
        let mut session = crate::state::SessionState::new(description.clone(), run).unwrap();
        let owner = NodeIdentity {
            id: "router".into(),
            kind: "fixture.custom_router".into(),
            path: vec![],
        };
        let mut events = vec![
            LifecycleKind::WorkflowStarted {
                elapsed_ns: Count::ZERO,
            },
            LifecycleKind::NodeStarted {
                node: owner.clone(),
                position: Count::ZERO,
                elapsed_ns: Count::ZERO,
                selected_inputs: vec![],
            },
        ];
        let paths = ["first", "second"].map(|binding| {
            vec![ScopePathEntry::Call {
                call_id: ScopePathEntry::binding_key("router", binding),
            }]
        });
        for (index, path) in paths.iter().enumerate() {
            let leaf = NodeIdentity {
                id: "leaf".into(),
                kind: "fixture.task".into(),
                path: path.clone(),
            };
            events.extend([
                LifecycleKind::CallStarted {
                    path: path.clone(),
                    elapsed_ns: Count::ZERO,
                },
                LifecycleKind::NodeStarted {
                    node: leaf.clone(),
                    position: Count::ZERO,
                    elapsed_ns: Count::ZERO,
                    selected_inputs: vec![],
                },
                LifecycleKind::NodeFinished {
                    node: leaf,
                    position: Count::ZERO,
                    elapsed_ns: Count::try_from(10).unwrap(),
                    duration_ns: Some(Count::try_from(index as i64 + 1).unwrap()),
                    outcome: Outcome::Succeeded,
                    produced_ports: vec![],
                    skipped_ports: vec![],
                    failure: None,
                    loop_summary: None,
                },
                LifecycleKind::CallFinished {
                    path: path.clone(),
                    elapsed_ns: Count::ZERO,
                    outcome: LoopPassOutcome::Completed,
                },
            ]);
        }
        events.extend([
            LifecycleKind::NodeFinished {
                node: owner,
                position: Count::ZERO,
                elapsed_ns: Count::ZERO,
                duration_ns: Some(Count::ZERO),
                outcome: Outcome::Succeeded,
                produced_ports: vec![],
                skipped_ports: vec![],
                failure: None,
                loop_summary: None,
            },
            LifecycleKind::WorkflowFinished {
                elapsed_ns: Count::ZERO,
                outcome: Outcome::Succeeded,
                failure_node_id: None,
                failure: None,
            },
        ]);
        for (sequence, event) in events.into_iter().enumerate() {
            assert_eq!(
                session
                    .apply(LifecycleEvent {
                        workflow_id: description.workflow_id.clone(),
                        run_id: run,
                        sequence: Count::try_from(sequence as i64 + 1).unwrap(),
                        event,
                    })
                    .unwrap(),
                crate::state::Admission::Applied
            );
        }
        let snapshot = session.snapshot();
        assert_eq!(snapshot.observation.protocol_conflicts, 0);
        assert_eq!(snapshot.loop_passes.len(), 2);
        let mut view = ObservationView::new(&description).unwrap();
        view.expand_all_bodies();
        for (index, path) in paths.iter().enumerate() {
            view.state.selected = view
                .root
                .display_index_for_scoped_node(&[path[0].node_id().to_owned()], "leaf")
                .unwrap();
            view.state.sync_scope(&view.root);
            let pass = view.state.pass(&snapshot).unwrap();
            assert_eq!(&pass.path, path);
            let nodes = inline_observations(
                &view.root,
                &description,
                &snapshot,
                &view.state.history_offsets(),
            );
            assert_eq!(
                nodes[view.state.selected].duration_ns,
                Some(Count::try_from(index as i64 + 1).unwrap())
            );
        }
        // Folding the physical receiver folds every binding, not only the first.
        view.state.selected = view
            .root
            .display_index_for_scoped_node(&[], "router")
            .unwrap();
        let selected = view.selected_body().unwrap();
        for (display, count) in [(BodyDisplay::Hidden, 1), (BodyDisplay::Expanded, 3)] {
            view.set_body_state(&selected, display).unwrap();
            assert_eq!(view.root.nodes().len(), count);
            for path in &paths {
                let key = [path[0].node_id().to_owned()];
                assert_eq!(
                    view.body_states
                        .get(key.as_slice())
                        .copied()
                        .unwrap_or_default(),
                    display
                );
            }
            assert_eq!(view.root.nodes()[view.state.selected].id, "router");
        }
    }

    #[test]
    fn keyboard_folding_preserves_authored_binding_shaped_call_ids() {
        use mf_telemetry::event::ScopePathEntry;
        use serde_json::json;

        fn compiled(nodes: serde_json::Value, order: &[&str]) -> mf_runtime::CompiledGraph {
            mf_runtime::CompiledGraph {
                definition: serde_json::from_value(json!({
                    "version":"2026-10-28", "dependencies":{}, "nodes":nodes
                }))
                .unwrap(),
                execution_order: order.iter().map(|id| (*id).into()).collect(),
                relations: Default::default(),
                children: Default::default(),
            }
        }

        for nested in [false, true] {
            let authored = ScopePathEntry::binding_key("invoke", "authored");
            let bound = ScopePathEntry::binding_key("invoke", "provided");
            let parent: Vec<String> = if nested { vec!["outer".into()] } else { vec![] };
            let authored_key = ScopePathEntry::binding_key(&authored, "body");
            let authored_path = [parent.clone(), vec![authored_key]].concat();
            let bound_path = [parent.clone(), vec![bound]].concat();
            let mut scope = compiled(
                json!([
                    {"id":"invoke", "kind":"fixture.custom"},
                    {"id":authored, "kind":"fixture.custom"}
                ]),
                &["invoke", &authored],
            );
            scope.children.insert(
                authored.clone().into(),
                [(
                    "body".into(),
                    compiled(
                        json!([{"id":"authored_leaf", "kind":"fixture.task"}]),
                        &["authored_leaf"],
                    ),
                )]
                .into(),
            );
            scope.children.insert(
                "invoke".into(),
                [(
                    "provided".into(),
                    compiled(
                        json!([{"id":"bound_leaf", "kind":"fixture.task"}]),
                        &["bound_leaf"],
                    ),
                )]
                .into(),
            );
            let root = if nested {
                let mut root =
                    compiled(json!([{"id":"outer", "kind":"workflow.call"}]), &["outer"]);
                scope.relations.key = Some("outer".into());
                root.children
                    .insert("outer".into(), [("body".into(), scope)].into());
                root
            } else {
                scope
            };
            let description = mf_runtime::describe_graph(&root).unwrap();
            let snapshot = crate::state::SessionState::new(description.clone(), RunId::new())
                .unwrap()
                .snapshot();
            let traces = TraceSnapshot::default();
            let logs = LogSnapshot::default();
            let mut view = ObservationView::new(&description).unwrap();
            view.expand_all_bodies();
            view.state.selected = view
                .root
                .display_index_for_scoped_node(&parent, &authored)
                .unwrap();
            for (key, expected) in [
                (KeyCode::Char('c'), false),
                (KeyCode::Char('c'), true),
                (KeyCode::Char('h'), false),
                (KeyCode::Char('l'), true),
                (KeyCode::Esc, false),
            ] {
                view.handle_navigation(key, &snapshot, &traces, &logs);
                assert_eq!(
                    view.body_states.contains_key(&authored_path),
                    expected,
                    "nested={nested}, {key:?}"
                );
                assert_eq!(view.body_states[&bound_path], BodyDisplay::Expanded);
                assert_eq!(view.root.nodes()[view.state.selected].id, authored);
                assert_eq!(
                    view.root
                        .display_index_for_scoped_node(&authored_path, "authored_leaf")
                        .is_some(),
                    expected
                );
                assert!(
                    view.root
                        .display_index_for_scoped_node(&bound_path, "bound_leaf")
                        .is_some()
                );
            }
        }
    }

    #[test]
    fn loop_views_preserve_navigation_and_compacted_stream_totals() {
        let description = WorkflowDescription {
            order_edges: Vec::new(),
            version: WorkflowDescriptionVersion::V2026_09_29,
            workflow_id: WorkflowId::try_from(format!("sha256:{}", "c".repeat(64))).unwrap(),
            nodes: vec![NodeDescription {
                id: "repeat".into(),
                kind: "loop.run".into(),
            }],
            data_edges: vec![],
            control_edges: vec![],
            execution_order: vec!["repeat".into()],
            execution: None,
            loop_bodies: vec![LoopBodyDescription {
                order_edges: Vec::new(),
                path: vec!["repeat".into()],
                source: Some("%loop".into()),
                state_outputs: [("value".into(), "value".into())].into(),
                nodes: vec![
                    NodeDescription {
                        id: "%loop".into(),
                        kind: "%loop".into(),
                    },
                    NodeDescription {
                        id: "child".into(),
                        kind: "fixture.node".into(),
                    },
                ],
                data_edges: vec![mf_telemetry::description::DataEdge {
                    exclusive: false,
                    from_node: "%loop".into(),
                    from_output: "value".into(),
                    to_node: "child".into(),
                    to_input: "input".into(),
                }],
                control_edges: vec![],
                execution_order: vec!["%loop".into(), "child".into()],
                clusters: Vec::new(),
            }],
            clusters: Vec::new(),
        };
        let mut view = ObservationView::new(&description).unwrap();
        view.expand_all_bodies();
        let child = view
            .root
            .display_index_for_scoped_node(&["repeat".into()], "child")
            .unwrap();
        view.state.selected = child;
        view.state.sync_scope(&view.root);
        let before_nodes = view.root.nodes().to_vec();
        let before_routes = view.root.routes().to_vec();
        let before_crossings = view.root.crossings().to_vec();
        let run_id = RunId::new();
        let mut session = crate::state::SessionState::new(description.clone(), run_id).unwrap();
        let count = |value| Count::try_from(value).unwrap();
        for (sequence, event) in [
            (
                1,
                LifecycleKind::WorkflowStarted {
                    elapsed_ns: Count::ZERO,
                },
            ),
            (
                2,
                LifecycleKind::LoopPassStarted {
                    path: vec![LoopPathEntry::Loop {
                        loop_id: "repeat".into(),
                        index: Count::ZERO,
                    }],
                    elapsed_ns: count(1),
                },
            ),
            (
                3,
                LifecycleKind::LoopPassStarted {
                    path: vec![LoopPathEntry::Loop {
                        loop_id: "repeat".into(),
                        index: count(1),
                    }],
                    elapsed_ns: count(2),
                },
            ),
        ] {
            session
                .apply(LifecycleEvent {
                    workflow_id: description.workflow_id.clone(),
                    run_id,
                    sequence: count(sequence),
                    event,
                })
                .unwrap();
        }
        let mut snapshot = session.snapshot();
        for (index, pass) in snapshot.loop_passes.iter_mut().enumerate() {
            pass.stream_invocation = Some(index as u64 + 10);
        }
        assert_eq!(view.state.pass(&snapshot).unwrap().path[0].index().get(), 1);
        let traces = TraceSnapshot::default();
        let logs = LogSnapshot::default();
        view.handle_navigation(KeyCode::Char('['), &snapshot, &traces, &logs);
        assert_eq!(view.state.pass(&snapshot).unwrap().path[0].index().get(), 0);
        assert_eq!(
            view.state.pass(&snapshot).unwrap().stream_invocation,
            Some(10)
        );
        assert_eq!(view.root.nodes(), before_nodes);
        assert_eq!(view.root.routes(), before_routes);
        assert_eq!(view.root.crossings(), before_crossings);
        view.handle_navigation(KeyCode::Char(']'), &snapshot, &traces, &logs);
        assert_eq!(view.state.pass(&snapshot).unwrap().path[0].index().get(), 1);
        assert_eq!(
            view.state.pass(&snapshot).unwrap().stream_invocation,
            Some(11)
        );
        assert_eq!(view.root.routes(), before_routes);
        view.handle_navigation(KeyCode::Char('h'), &snapshot, &traces, &logs);
        assert!(view.state.path.is_empty());
        snapshot.stream = Some(crate::state::StreamSnapshot {
            hidden_invocations: 1000,
            ..Default::default()
        });
        snapshot.loop_overviews[0].completed_passes = 1000;
        let capture = CaptureView {
            stdout_open: false,
            stderr_open: false,
            stderr_tail: String::new(),
            stderr_dropped: 0,
            error: None,
        };
        let text = details_text(snapshot.nodes.first(), None, &snapshot, &capture, "");
        assert!(text.contains("Completed passes: 1000"));
        assert!(text.contains("Older invocation details hidden: 1000"));
        snapshot.nodes[0].kind = "fixture.stateful".into();
        snapshot.loop_overviews[0].loop_id = LoopPathEntry::binding_key("repeat", "body");
        let text = details_text(snapshot.nodes.first(), None, &snapshot, &capture, "");
        assert!(text.contains("Completed passes: 1000"));
    }

    fn edge_flow_fixture() -> WorkflowDescription {
        WorkflowDescription::from_json(&serde_json::to_vec(&serde_json::json!({
            "version":"2026-11-09", "workflow_id":format!("sha256:{}", "e".repeat(64)),
            "execution":{"mode":"single"},
            "nodes":[{"id":"B", "kind":"builtin.constant"}, {"id":"C", "kind":"builtin.constant"}, {"id":"A", "kind":"workflow.call"}],
            "execution_order":["B", "C", "A"], "data_edges":[], "control_edges":[],
            "loop_bodies":[
                {"path":["B"], "nodes":[{"id":"leaf", "kind":"fixture.B"}, {"id":"nested", "kind":"workflow.call"}], "execution_order":["leaf", "nested"], "data_edges":[], "control_edges":[]},
                {"path":["B", "nested"], "nodes":[{"id":"leaf", "kind":"fixture.nested"}], "execution_order":["leaf"], "data_edges":[], "control_edges":[]},
                {"path":["C"], "nodes":[{"id":"leaf", "kind":"fixture.C"}], "execution_order":["leaf"], "data_edges":[], "control_edges":[]},
                {"path":["A"], "nodes":[{"id":"leaf", "kind":"fixture.A"}, {"id":"invoke", "kind":"workflow.call"}, {"id":"each", "kind":"workflow.iteration"}], "execution_order":["leaf", "invoke", "each"], "data_edges":[], "control_edges":[]},
                {"path":["A", "each"], "source":"%iteration", "nodes":[{"id":"%iteration", "kind":"%iteration"}, {"id":"invoke", "kind":"workflow.call"}], "execution_order":["%iteration", "invoke"], "data_edges":[], "control_edges":[]}
            ]
        })).unwrap()).unwrap()
    }

    #[test]
    fn edge_flow_follow_and_details_stay_with_invoker_without_static_duplicates() {
        use mf_telemetry::event::{FlowOrigin, NodeIdentity, ScopePathEntry};
        let description = edge_flow_fixture();
        let run_id = RunId::new();
        let mut session = crate::state::SessionState::new(description.clone(), run_id).unwrap();
        let count = |value| Count::try_from(value).unwrap();
        let parent = vec![ScopePathEntry::Call {
            call_id: "A".into(),
        }];
        let path = |target: &str| {
            vec![
                parent[0].clone(),
                ScopePathEntry::Flow {
                    call_id: "invoke".into(),
                    definition: FlowOrigin {
                        workflow_id: description.workflow_id.clone(),
                        path: vec![target.into()],
                    },
                },
            ]
        };
        let mut events = vec![
            LifecycleKind::WorkflowStarted {
                elapsed_ns: Count::ZERO,
            },
            LifecycleKind::CallStarted {
                path: parent.clone(),
                elapsed_ns: count(1),
            },
            LifecycleKind::NodeStarted {
                node: NodeIdentity {
                    id: "invoke".into(),
                    kind: "workflow.call".into(),
                    path: parent.clone(),
                },
                position: count(1),
                selected_inputs: vec![],
                elapsed_ns: count(2),
            },
            LifecycleKind::CallStarted {
                path: path("B"),
                elapsed_ns: count(2),
            },
            LifecycleKind::NodeStarted {
                node: NodeIdentity {
                    id: "leaf".into(),
                    kind: "fixture.B".into(),
                    path: path("B"),
                },
                position: Count::ZERO,
                selected_inputs: vec![],
                elapsed_ns: count(3),
            },
        ];
        let mut nested = path("B");
        nested.push(ScopePathEntry::Call {
            call_id: "nested".into(),
        });
        events.extend([
            LifecycleKind::NodeStarted {
                node: NodeIdentity {
                    id: "nested".into(),
                    kind: "workflow.call".into(),
                    path: path("B"),
                },
                position: count(1),
                selected_inputs: vec![],
                elapsed_ns: count(4),
            },
            LifecycleKind::CallStarted {
                path: nested.clone(),
                elapsed_ns: count(4),
            },
            LifecycleKind::NodeStarted {
                node: NodeIdentity {
                    id: "leaf".into(),
                    kind: "fixture.nested".into(),
                    path: nested,
                },
                position: Count::ZERO,
                selected_inputs: vec![],
                elapsed_ns: count(5),
            },
            LifecycleKind::CallStarted {
                path: path("C"),
                elapsed_ns: count(6),
            },
            LifecycleKind::NodeStarted {
                node: NodeIdentity {
                    id: "leaf".into(),
                    kind: "fixture.C".into(),
                    path: path("C"),
                },
                position: Count::ZERO,
                selected_inputs: vec![],
                elapsed_ns: count(7),
            },
        ]);
        for (index, event) in events.into_iter().enumerate() {
            session
                .apply(LifecycleEvent {
                    workflow_id: description.workflow_id.clone(),
                    run_id,
                    sequence: count(index as i64 + 1),
                    event,
                })
                .unwrap();
        }
        let snapshot = session.snapshot();
        let mut view = ObservationView::new(&description).unwrap();
        view.expand_all_bodies();
        view.state.follow_latest(&snapshot, &view.root);
        assert_eq!(view.root.node_path(view.state.selected), ["A"]);
        assert_eq!(view.root.nodes()[view.state.selected].id, "invoke");
        assert!(description.body(&["A".into(), "invoke".into()]).is_none());
        let nodes = inline_observations(&view.root, &description, &snapshot, &BTreeMap::new());
        assert!(
            nodes
                .iter()
                .filter(|node| node.id == "leaf")
                .all(|node| node.status == crate::state::NodeStatus::Pending)
        );
        let selected = NodeObservation::pending("invoke", "workflow.call");
        let details = flow_invocation_details(
            &description,
            &snapshot,
            &["A".into()],
            Some(&selected),
            scope_pass(&snapshot, &["A".into()], &BTreeMap::new()),
            None,
        );
        assert!(details.contains("Target definition: B"));
        assert!(details.contains("Target definition: C"));
        assert!(details.contains("fixture.B · Running"));
        assert!(details.contains("fixture.C · Running"));
        assert!(details.contains("fixture.nested · Running"));
        assert_eq!(
            snapshot
                .loop_passes
                .iter()
                .filter(|pass| pass.path.last().is_some_and(ScopePathEntry::is_flow))
                .count(),
            2
        );
        let pips = execution_pips(&view.pip_layout, &nodes, &description, &snapshot);
        assert_eq!(pips.len(), 3);
        for pip in &pips {
            let projected = pip.observations(&view.pip_layout, &nodes).unwrap();
            let source = view.pip_layout.sources(pip.display)[0];
            assert_eq!(projected[source].status, NodeStatus::Running);
            assert!(projected[source].kind.starts_with("fixture."));
        }
        let text = render_chat_execution(&view, &snapshot);
        assert_eq!(text.matches(" Running: ").count(), 3, "{text}");
        assert!(text.contains("invoke → B / nested / leaf"), "{text}");
        assert!(text.contains("invoke → C / leaf"), "{text}");
        let mut compact = snapshot.clone();
        for pass in &mut compact.loop_passes {
            let path = description.scope_definition_path(&pass.path).unwrap();
            let body = description.body(&path).unwrap();
            pass.compact_statuses = body
                .execution_order
                .iter()
                .map(|id| {
                    pass.nodes
                        .iter()
                        .find(|node| &node.id == id)
                        .map(|node| node.status)
                })
                .collect();
            pass.nodes.clear();
        }
        assert_eq!(
            execution_pips(&view.pip_layout, &nodes, &description, &compact).len(),
            3
        );
        for pass in &mut compact.loop_passes {
            pass.interrupted = true;
        }
        let nodes = inline_observations(&view.pip_layout, &description, &compact, &BTreeMap::new());
        assert!(execution_pips(&view.pip_layout, &nodes, &description, &compact).is_empty());
    }

    #[test]
    fn dynamic_pips_do_not_hide_independent_static_callers_of_the_same_definition() {
        use mf_telemetry::event::FlowOrigin;

        let description = edge_flow_fixture();
        let mut snapshot = crate::state::SessionState::new(description.clone(), RunId::new())
            .unwrap()
            .snapshot();
        let mut leaf = NodeObservation::pending("leaf", "fixture.B");
        leaf.status = NodeStatus::Running;
        let mut invoker = NodeObservation::pending("invoke", "workflow.call");
        invoker.status = NodeStatus::Running;
        let parent = vec![ScopePathEntry::Call {
            call_id: "A".into(),
        }];
        let mut dynamic = parent.clone();
        dynamic.push(ScopePathEntry::Flow {
            call_id: "invoke".into(),
            definition: FlowOrigin {
                workflow_id: description.workflow_id.clone(),
                path: vec!["B".into()],
            },
        });
        for (path, nodes) in [
            (
                vec![ScopePathEntry::Call {
                    call_id: "B".into(),
                }],
                vec![leaf.clone()],
            ),
            (parent, vec![invoker]),
            (dynamic, vec![leaf]),
        ] {
            snapshot.loop_passes.push(LoopPassObservation {
                path,
                nodes,
                started: true,
                outcome: None,
                interrupted: false,
                stream_invocation: None,
                compact_statuses: vec![],
            });
        }
        let view = ObservationView::new(&description).unwrap();
        let nodes =
            inline_observations(&view.pip_layout, &description, &snapshot, &BTreeMap::new());
        let pips = execution_pips(&view.pip_layout, &nodes, &description, &snapshot);
        assert_eq!(pips.len(), 2);
        assert_eq!(pips[0].display, pips[1].display);
        assert!(pips[0].key != pips[1].key);
        assert!(pips.iter().any(|pip| pip.title == "B / leaf"));
        assert!(pips.iter().any(|pip| pip.title == "A / invoke → B / leaf"));
        let chat = render_chat_execution(&view, &snapshot);
        assert_eq!(chat.matches(" Running: ").count(), 2, "{chat}");
    }

    #[test]
    fn edge_flow_iteration_details_preserve_item_and_dynamic_scope_identity() {
        use crate::state::{IterationEvent, IterationRecord};
        use mf_telemetry::{
            event::{FlowOrigin, NodeIdentity, ScopePathEntry},
            iteration::IterationContext,
        };
        let description = edge_flow_fixture();
        let mut session =
            crate::state::SessionState::new(description.clone(), RunId::new()).unwrap();
        let count = |value| Count::try_from(value).unwrap();
        let context = IterationContext {
            invocation: count(1),
            index: count(3),
            sequence: count(1),
            elapsed_ns: count(1),
            iteration_path: vec!["A".into(), "each".into()],
            body_path: vec!["A".into(), "each".into()],
            parent_path: vec![ScopePathEntry::Call {
                call_id: "A".into(),
            }],
            parent_stream_invocation: None,
        };
        session
            .apply_iteration(IterationRecord {
                context: context.clone(),
                event: IterationEvent::ItemStarted,
                correlation: None,
            })
            .unwrap();
        for (index, target) in ["B", "C"].into_iter().enumerate() {
            let scope = vec![ScopePathEntry::Flow {
                call_id: "invoke".into(),
                definition: FlowOrigin {
                    workflow_id: description.workflow_id.clone(),
                    path: vec![target.into()],
                },
            }];
            let mut context = context.clone();
            context.body_path = vec![target.into()];
            context.sequence = count(index as i64 + 2);
            context.elapsed_ns = count(index as i64 + 2);
            session
                .apply_iteration(IterationRecord {
                    context,
                    event: IterationEvent::NodeStarted {
                        node: NodeIdentity {
                            id: "leaf".into(),
                            kind: format!("fixture.{target}"),
                            path: scope,
                        },
                        selected_inputs: vec![],
                    },
                    correlation: None,
                })
                .unwrap();
        }
        let snapshot = session.snapshot();
        let item = &snapshot.iterations.items[0];
        assert_eq!(item.identity.index.get(), 3);
        assert_eq!(item.nodes.len(), 2);
        assert_ne!(item.nodes[0].runtime_path, item.nodes[1].runtime_path);
        let mut view = ObservationView::new(&description).unwrap();
        view.expand_all_bodies();
        view.state.follow_latest(&snapshot, &view.root);
        assert_eq!(view.root.node_path(view.state.selected), ["A", "each"]);
        assert_eq!(view.root.nodes()[view.state.selected].id, "invoke");
        let selected = NodeObservation::pending("invoke", "workflow.call");
        let details = flow_invocation_details(
            &description,
            &snapshot,
            &["A".into(), "each".into()],
            Some(&selected),
            None,
            Some(item),
        );
        assert!(details.contains("Flow invocation in item 1:3"));
        assert!(details.contains("Target definition: B"));
        assert!(details.contains("Target definition: C"));
        let mut invalid = snapshot
            .iterations
            .latest_node_event
            .as_ref()
            .unwrap()
            .clone();
        if let ScopePathEntry::Flow { call_id, .. } = &mut invalid.node.path[0] {
            *call_id = "missing".into();
        }
        invalid.context.sequence = count(4);
        assert!(
            session
                .apply_iteration(IterationRecord {
                    context: invalid.context,
                    event: IterationEvent::NodeStarted {
                        node: invalid.node,
                        selected_inputs: vec![]
                    },
                    correlation: None
                })
                .is_err()
        );
    }

    #[test]
    fn named_tool_pips_replace_waiting_routers_with_the_deepest_running_node() {
        use crate::state::{IterationEvent, IterationRecord};
        use mf_telemetry::{event::NodeIdentity, iteration::IterationContext};

        let route = ScopePathEntry::binding_key("execute", "calculator");
        let agent = vec!["agent".to_owned()];
        let dispatch = vec!["agent".to_owned(), "dispatch".to_owned()];
        let target = [dispatch.clone(), vec![route.clone()]].concat();
        let description: WorkflowDescription = serde_json::from_value(serde_json::json!({
            "version":"2026-11-09", "workflow_id":format!("sha256:{}", "d".repeat(64)),
            "execution":{"mode":"single"},
            "nodes":[{"id":"agent", "kind":"workflow.call"}],
            "execution_order":["agent"], "data_edges":[], "control_edges":[],
            "loop_bodies":[
                {"path":agent, "nodes":[{"id":"dispatch", "kind":"builtin.iteration"}],
                 "execution_order":["dispatch"], "data_edges":[], "control_edges":[]},
                {"path":dispatch, "source":"%iteration", "nodes":[{"id":"%iteration", "kind":"%iteration"}, {"id":"execute", "kind":"builtin.router"}],
                 "execution_order":["%iteration", "execute"], "data_edges":[], "control_edges":[]},
                {"path":target, "nodes":[{"id":"calculate", "kind":"builtin.code"}],
                 "execution_order":["calculate"], "data_edges":[], "control_edges":[]}
            ]
        })).unwrap();
        let mut session =
            crate::state::SessionState::new(description.clone(), RunId::new()).unwrap();
        for index in 0..2 {
            for (offset, body_path, node) in [
                (
                    1,
                    dispatch.clone(),
                    NodeIdentity {
                        id: "execute".into(),
                        kind: "builtin.router".into(),
                        path: vec![],
                    },
                ),
                (
                    2,
                    target.clone(),
                    NodeIdentity {
                        id: "calculate".into(),
                        kind: "builtin.code".into(),
                        path: vec![ScopePathEntry::Call {
                            call_id: route.clone(),
                        }],
                    },
                ),
            ] {
                session
                    .apply_iteration(IterationRecord {
                        context: IterationContext {
                            invocation: Count::try_from(1).unwrap(),
                            index: Count::try_from(index).unwrap(),
                            sequence: Count::try_from(index * 2 + offset).unwrap(),
                            elapsed_ns: Count::try_from(index * 2 + offset).unwrap(),
                            iteration_path: dispatch.clone(),
                            body_path,
                            parent_path: vec![ScopePathEntry::Call {
                                call_id: "agent".into(),
                            }],
                            parent_stream_invocation: None,
                        },
                        event: IterationEvent::NodeStarted {
                            node,
                            selected_inputs: vec![],
                        },
                        correlation: None,
                    })
                    .unwrap();
            }
        }
        let mut snapshot = session.snapshot();
        snapshot.nodes[0].status = NodeStatus::Running;
        let mut view = ObservationView::new(&description).unwrap();
        let selected = view.root.display_index_for_node_id("agent").unwrap();
        assert_eq!(view.root.body_display(selected), Some(BodyDisplay::Summary));
        assert_eq!(
            view.execution
                .body_display(view.execution.display_index_for_node_id("agent").unwrap()),
            Some(BodyDisplay::Summary)
        );
        assert!(
            view.root
                .display_index_for_scoped_node(&dispatch, "execute")
                .is_none()
        );
        assert!(
            view.root
                .display_index_for_scoped_node(&target, "calculate")
                .is_some()
        );
        assert!(
            view.execution
                .display_index_for_scoped_node(&dispatch, "execute")
                .is_none()
        );
        assert!(
            view.execution
                .display_index_for_scoped_node(&target, "calculate")
                .is_some()
        );
        // Check the initial PiP layout before changing connection views can rebuild it.
        assert!(
            view.pip_layout
                .display_index_for_scoped_node(&dispatch, "execute")
                .is_some()
        );
        let initial_pips = render_chat_execution(&view, &snapshot);
        assert!(initial_pips.contains("agent [~]"), "{initial_pips}");
        assert!(
            initial_pips.contains(" Running: calculate · item 0"),
            "{initial_pips}"
        );
        assert!(
            initial_pips.contains(" Running: calculate · item 1"),
            "{initial_pips}"
        );

        let traces = TraceSnapshot::default();
        let logs = LogSnapshot::default();
        for (key, state) in [
            ('e', BodyDisplay::Summary),
            ('c', BodyDisplay::Hidden),
            ('c', BodyDisplay::Expanded),
            ('c', BodyDisplay::Summary),
        ] {
            view.handle_navigation(KeyCode::Char(key), &snapshot, &traces, &logs);
            assert_eq!(view.root.body_display(view.state.selected), Some(state));
            assert_eq!(view.root.nodes()[view.state.selected].id, "agent");
            assert_eq!(
                view.root
                    .display_index_for_scoped_node(&agent, "dispatch")
                    .is_some(),
                state == BodyDisplay::Expanded
            );
            assert!(
                view.root
                    .display_index_for_scoped_node(&dispatch, "execute")
                    .is_none()
            );
            assert_eq!(
                view.root
                    .display_index_for_scoped_node(&target, "calculate")
                    .is_some(),
                state != BodyDisplay::Hidden
            );
            assert_eq!(
                view.execution
                    .body_display(view.execution.display_index_for_node_id("agent").unwrap()),
                Some(BodyDisplay::Summary)
            );
        }
        // Lifecycle focus and the observation lookup still address the real iteration item.
        view.state.follow_latest(&snapshot, &view.root);
        assert_eq!(view.state.path, target);
        assert_eq!(view.state.iteration_items[&dispatch].index.get(), 1);
        view.handle_navigation(KeyCode::Char('h'), &snapshot, &traces, &logs);
        assert_eq!(
            view.root.body_display(view.state.selected),
            Some(BodyDisplay::Hidden)
        );
        assert_eq!(view.root.nodes()[view.state.selected].id, "agent");
        view.handle_navigation(KeyCode::Char('l'), &snapshot, &traces, &logs);
        assert_eq!(
            view.root.body_display(view.state.selected),
            Some(BodyDisplay::Expanded)
        );
        let dispatch_display = view
            .root
            .display_index_for_scoped_node(&agent, "dispatch")
            .unwrap();
        assert_eq!(
            view.root.body_display(dispatch_display),
            Some(BodyDisplay::Summary)
        );
        view.state.selected = dispatch_display;
        view.handle_navigation(KeyCode::Char('l'), &snapshot, &traces, &logs);
        assert!(
            view.root
                .display_index_for_scoped_node(&dispatch, "execute")
                .is_some()
        );
        view.state.selected = view.root.display_index_for_node_id("agent").unwrap();
        view.handle_navigation(KeyCode::Char('c'), &snapshot, &traces, &logs);
        let nodes =
            inline_observations(&view.pip_layout, &description, &snapshot, &BTreeMap::new());
        let pips = execution_pips(&view.pip_layout, &nodes, &description, &snapshot);
        assert_eq!(pips.len(), 2);
        for pip in &pips {
            assert_eq!(view.pip_layout.nodes()[pip.display].id, "calculate");
            let projected = pip.observations(&view.pip_layout, &nodes).unwrap();
            assert_eq!(
                projected[view.pip_layout.sources(pip.display)[0]].status,
                NodeStatus::Running
            );
        }
        let chat = render_chat_execution(&view, &snapshot);
        assert_eq!(chat.matches(" Running: ").count(), 2, "{chat}");
        assert!(chat.contains(" Running: calculate · item 0"), "{chat}");
        assert!(chat.contains(" Running: calculate · item 1"), "{chat}");
        assert!(!chat.contains(" Running: execute "), "{chat}");
        assert_eq!(view.description, description);
    }

    #[test]
    fn dynamic_tool_pips_follow_runtime_scopes_without_mixing_parallel_invocations() {
        use crate::state::{IterationEvent, IterationRecord};
        use mf_telemetry::{
            event::{FlowOrigin, NodeIdentity},
            iteration::IterationContext,
        };

        let mut description = edge_flow_fixture();
        let body = description
            .loop_bodies
            .iter_mut()
            .find(|body| body.path == ["A", "each"])
            .unwrap();
        body.nodes.push(NodeDescription {
            id: "other".into(),
            kind: "workflow.call".into(),
        });
        body.execution_order.push("other".into());
        let mut session =
            crate::state::SessionState::new(description.clone(), RunId::new()).unwrap();
        let mut sequence = 0_i64;
        let mut start = |index, body_path: Vec<String>, runtime, id: &str, kind: &str| {
            sequence += 1;
            session
                .apply_iteration(IterationRecord {
                    context: IterationContext {
                        invocation: Count::try_from(1).unwrap(),
                        index: Count::try_from(index).unwrap(),
                        sequence: Count::try_from(sequence).unwrap(),
                        elapsed_ns: Count::try_from(sequence).unwrap(),
                        iteration_path: vec!["A".into(), "each".into()],
                        body_path,
                        parent_path: vec![ScopePathEntry::Call {
                            call_id: "A".into(),
                        }],
                        parent_stream_invocation: None,
                    },
                    event: IterationEvent::NodeStarted {
                        node: NodeIdentity {
                            id: id.into(),
                            kind: kind.into(),
                            path: runtime,
                        },
                        selected_inputs: vec![],
                    },
                    correlation: Some((vec![1; 16], vec![sequence as u8; 8])),
                })
                .unwrap();
        };
        let flow = |id: &str| ScopePathEntry::Flow {
            call_id: id.into(),
            definition: FlowOrigin {
                workflow_id: description.workflow_id.clone(),
                path: vec!["B".into()],
            },
        };
        for invoker in ["invoke", "other"] {
            start(
                0,
                vec!["A".into(), "each".into()],
                vec![],
                invoker,
                "workflow.call",
            );
            start(
                0,
                vec!["B".into()],
                vec![flow(invoker)],
                "leaf",
                "fixture.B",
            );
        }
        start(
            1,
            vec!["A".into(), "each".into()],
            vec![],
            "invoke",
            "workflow.call",
        );
        start(
            1,
            vec!["B".into()],
            vec![flow("invoke")],
            "nested",
            "workflow.call",
        );
        start(
            1,
            vec!["B".into(), "nested".into()],
            vec![
                flow("invoke"),
                ScopePathEntry::Call {
                    call_id: "nested".into(),
                },
            ],
            "leaf",
            "fixture.nested",
        );

        let snapshot = session.snapshot();
        let mut view = ObservationView::new(&description).unwrap();
        view.set_body_state(&["A".into()], BodyDisplay::Hidden)
            .unwrap();
        let nodes =
            inline_observations(&view.pip_layout, &description, &snapshot, &BTreeMap::new());
        let pips = execution_pips(&view.pip_layout, &nodes, &description, &snapshot);
        assert_eq!(pips.len(), 3);
        assert_eq!(
            pips.iter()
                .filter(|pip| pip.title.contains("item 0"))
                .count(),
            2
        );
        let mut correlations = BTreeSet::new();
        for pip in &pips {
            assert_eq!(view.pip_layout.nodes()[pip.display].id, "leaf");
            let projected = pip.observations(&view.pip_layout, &nodes).unwrap();
            let source = view.pip_layout.sources(pip.display)[0];
            assert_eq!(projected[source].status, NodeStatus::Running);
            assert!(correlations.insert(projected[source].correlation.clone().unwrap()));
        }
        assert_eq!(
            pips.iter()
                .filter(|pip| pip.title.contains("invoke → B"))
                .count(),
            2
        );
        assert_eq!(
            pips.iter()
                .filter(|pip| pip.title.contains("other → B"))
                .count(),
            1
        );
        let receiver = LoopbackReceiver::bind(description.clone(), RunId::new()).unwrap();
        let text = render_parallel_pips_for_layout(
            &view.pip_layout,
            &nodes,
            &description,
            &snapshot,
            &receiver.reader(),
            128,
            64,
        );
        assert_eq!(text.matches(" Running: ").count(), 3, "{text}");
        let chat = render_chat_execution(&view, &snapshot);
        assert_eq!(chat.matches(" Running: ").count(), 3, "{chat}");
        assert!(!chat.contains(" Running: invoke "), "{chat}");
        let mut finished = snapshot.clone();
        finished.iterations.items[0].closed = true;
        finished.iterations.items[1].interrupted = true;
        let nodes =
            inline_observations(&view.pip_layout, &description, &finished, &BTreeMap::new());
        assert!(execution_pips(&view.pip_layout, &nodes, &description, &finished).is_empty());
        finished.iterations.items[1].interrupted = false;
        finished.iterations.items[1].outcome = Some(mf_telemetry::event::Outcome::Succeeded);
        let nodes =
            inline_observations(&view.pip_layout, &description, &finished, &BTreeMap::new());
        assert!(execution_pips(&view.pip_layout, &nodes, &description, &finished).is_empty());
    }

    #[test]
    fn stdout_spool_limit_preserves_the_available_prefix() {
        let mut capture = Capture::new(Some(MAX_STDOUT_BYTES)).unwrap();
        capture.written = MAX_STDOUT_BYTES - 2;
        capture.store_stdout(&[1, 0, 255, 4]);
        assert_eq!(capture.written, MAX_STDOUT_BYTES);
        assert!(capture.error.as_deref().unwrap().contains("spool limit"));
        let spool = capture.spool.as_mut().unwrap();
        spool.seek(SeekFrom::Start(0)).unwrap();
        let mut bytes = Vec::new();
        spool.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, [1, 0]);
    }

    #[test]
    fn stdout_spool_write_failure_is_reported() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("read-only-spool");
        std::fs::write(&path, []).unwrap();
        let mut capture = Capture::new(Some(MAX_STDOUT_BYTES)).unwrap();
        capture.spool = Some(File::open(path).unwrap());
        capture.store_stdout(b"result");
        assert!(
            capture
                .error
                .as_deref()
                .unwrap()
                .contains("spool write failed")
        );
    }

    #[test]
    fn capture_worker_drains_a_full_pipe_without_rendering() {
        let child = Command::new("sh")
            .arg("-c")
            .arg("dd if=/dev/zero bs=65536 count=16 2>/dev/null; dd if=/dev/zero bs=65536 count=32 1>&2 2>/dev/null")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut child: Box<dyn ChildWrapper> = Box::new(child);
        let capture = Arc::new(Mutex::new(Capture::new(Some(MAX_STDOUT_BYTES)).unwrap()));
        capture.lock().unwrap().attach(&mut child).unwrap();
        let mut worker = CaptureWorker::start(Arc::clone(&capture), None);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let view = worker.view();
            if child.try_wait().unwrap().is_some() && !view.stdout_open && !view.stderr_open {
                break;
            }
            if Instant::now() >= deadline {
                child.start_kill().unwrap();
                panic!("capture worker did not drain a full stdout pipe");
            }
            thread::sleep(Duration::from_millis(10));
        }
        worker.stop();
        let capture = capture.lock().unwrap();
        assert_eq!(capture.written, 1_048_576);
        assert_eq!(capture.stderr_tail.len(), MAX_STDERR_BYTES);
        assert_eq!(capture.stderr_dropped, MAX_STDERR_BYTES as u64);
        assert!(capture.error.is_none());
    }

    fn router_fixture() -> WorkflowDescription {
        use serde_json::json;

        let routes = [("first", "calculate"), ("second", "search")].map(|(route, id)| {
            json!({
                "path":[ScopePathEntry::binding_key("execute", route)],
                "nodes":[{"id":id, "kind":"builtin.code"}], "execution_order":[id],
                "data_edges":[], "control_edges":[]
            })
        });
        serde_json::from_value(json!({
            "version":"2026-11-09", "workflow_id":format!("sha256:{}", "b".repeat(64)),
            "execution":{"mode":"single"}, "nodes":[{"id":"execute", "kind":"builtin.router"}],
            "execution_order":["execute"], "data_edges":[], "control_edges":[], "loop_bodies":routes
        }))
        .unwrap()
    }

    #[test]
    fn router_children_are_visible_before_execution_and_keep_independent_state() {
        let selected = vec![ScopePathEntry::binding_key("execute", "first")];
        let unused = vec![ScopePathEntry::binding_key("execute", "second")];
        let description = router_fixture();
        let view = ObservationView::new(&description).unwrap();
        let execute = view.root.display_index_for_node_id("execute").unwrap();
        assert_eq!(view.root.body_display(execute), Some(BodyDisplay::Summary));
        assert!(view.root.can_summarize_body(execute));
        assert_eq!(
            view.execution
                .body_display(view.execution.display_index_for_node_id("execute").unwrap()),
            Some(BodyDisplay::Summary)
        );
        let first = view
            .root
            .display_index_for_scoped_node(&selected, "calculate")
            .unwrap();
        let second = view
            .root
            .display_index_for_scoped_node(&unused, "search")
            .unwrap();
        assert_eq!(view.root.nodes()[first].id, "calculate");
        assert_eq!(view.root.nodes()[second].id, "search");
        assert_eq!(view.root.node_path(first), selected.as_slice());
        assert_eq!(view.root.node_path(second), unused.as_slice());
        assert!(
            view.pip_layout
                .display_index_for_scoped_node(&selected, "calculate")
                .is_some()
        );
        let mut snapshot = crate::state::SessionState::new(description.clone(), RunId::new())
            .unwrap()
            .snapshot();
        let observed = inline_observations(&view.root, &description, &snapshot, &BTreeMap::new());
        assert_eq!(
            observed[view.root.sources(first)[0]].status,
            NodeStatus::Pending
        );
        assert_eq!(
            observed[view.root.sources(second)[0]].status,
            NodeStatus::Pending
        );
        snapshot.nodes[0].status = NodeStatus::Running;
        let mut calculate = NodeObservation::pending("calculate", "builtin.code");
        calculate.status = NodeStatus::Running;
        snapshot.loop_passes.push(LoopPassObservation {
            path: vec![ScopePathEntry::Call {
                call_id: selected[0].clone(),
            }],
            nodes: vec![calculate],
            started: true,
            outcome: None,
            interrupted: false,
            stream_invocation: None,
            compact_statuses: Vec::new(),
        });
        let observed = inline_observations(&view.root, &description, &snapshot, &BTreeMap::new());
        assert_eq!(
            observed[view.root.sources(first)[0]].status,
            NodeStatus::Running
        );
        assert_eq!(
            observed[view.root.sources(second)[0]].status,
            NodeStatus::Pending
        );
        assert_eq!(running_display_nodes(&view.root, &observed), vec![first]);
        let chat = render_chat_execution(&view, &snapshot);
        assert_eq!(chat.matches(" Running: ").count(), 1, "{chat}");
        assert!(!chat.contains(" Running: execute "), "{chat}");
    }

    #[test]
    fn router_toggles_only_between_inline_routes_and_fully_folded() {
        let description = router_fixture();
        let mut view = ObservationView::new(&description).unwrap();
        let reader = ObservationReader::detached(description, RunId::new()).unwrap();
        let first = [ScopePathEntry::binding_key("execute", "first")];
        let second = [ScopePathEntry::binding_key("execute", "second")];
        for (key, expected) in [
            ('c', BodyDisplay::Hidden),
            ('c', BodyDisplay::Summary),
            ('l', BodyDisplay::Summary),
            ('h', BodyDisplay::Hidden),
            ('l', BodyDisplay::Summary),
        ] {
            view.handle_key(KeyCode::Char(key), &reader);
            assert_eq!(view.root.nodes()[view.state.selected].id, "execute");
            assert_eq!(view.root.body_display(view.state.selected), Some(expected));
            for (path, id) in [(&first, "calculate"), (&second, "search")] {
                assert_eq!(
                    view.body_states
                        .get(path.as_slice())
                        .copied()
                        .unwrap_or_default(),
                    expected
                );
                assert_eq!(
                    view.root.display_index_for_scoped_node(path, id).is_some(),
                    expected == BodyDisplay::Summary
                );
            }
        }
        view.state.selected = view
            .root
            .display_index_for_scoped_node(&first, "calculate")
            .unwrap();
        view.state.sync_scope(&view.root);
        view.handle_key(KeyCode::Char('d'), &reader);
        let screen = render_observation_screen(
            &mut view,
            &reader,
            &CaptureView::default(),
            Duration::ZERO,
            None,
            Presentation::Preview,
        );
        assert!(screen.contains("calculate (builtin.code)"), "{screen}");
        view.handle_key(KeyCode::Esc, &reader);
        view.handle_key(KeyCode::Esc, &reader);
        assert_eq!(view.root.nodes().len(), 1);
        assert_eq!(view.root.nodes()[view.state.selected].id, "execute");
        assert_eq!(
            view.root.body_display(view.state.selected),
            Some(BodyDisplay::Hidden)
        );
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

    fn render_observation_screen(
        view: &mut ObservationView,
        reader: &ObservationReader,
        capture: &CaptureView,
        elapsed: Duration,
        status: Option<ExitStatus>,
        presentation: Presentation,
    ) -> String {
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
        view.draw_observation(
            &mut terminal,
            reader,
            capture,
            elapsed,
            status,
            presentation,
        )
        .unwrap();
        buffer_text(terminal.backend().buffer())
    }

    #[test]
    fn preview_presents_a_described_workflow_without_execution_state() {
        let description = scope_fixture();
        let mut view = ObservationView::new(&description).unwrap();
        let reader = ObservationReader::detached(description, RunId::new()).unwrap();
        let capture = CaptureView::default();
        let preview = render_observation_screen(
            &mut view,
            &reader,
            &capture,
            Duration::ZERO,
            None,
            Presentation::Preview,
        );
        assert!(preview.contains("Preview  |  Scope: root"), "{preview}");
        assert!(preview.contains("Description: static"), "{preview}");
        assert!(preview.contains("q close"), "{preview}");
        assert!(!preview.contains("Process:"), "{preview}");
        assert!(!preview.contains("Delivery:"), "{preview}");
        assert!(!preview.contains("Ctrl-C interrupt"), "{preview}");

        // The same description keeps observed framing when a run is supervised.
        let running = render_observation_screen(
            &mut view,
            &reader,
            &capture,
            Duration::from_secs(1),
            None,
            Presentation::Live,
        );
        assert!(running.contains("Process: Running"), "{running}");
        assert!(running.contains("Delivery:"), "{running}");
        assert!(running.contains("Ctrl-C interrupt"), "{running}");

        let exited = render_observation_screen(
            &mut view,
            &reader,
            &capture,
            Duration::from_secs(1),
            Some(ExitStatus::from_raw(0)),
            Presentation::Live,
        );
        assert!(exited.contains("Process: Exited: 0"), "{exited}");
        assert!(exited.contains("q/Enter close"), "{exited}");

        // Keys still navigate the described graph; only execution state is absent.
        let selected = view.state.selected;
        view.handle_key(KeyCode::Tab, &reader);
        assert_ne!(view.state.selected, selected);
    }

    fn preview_session_terminal() -> Terminal<ratatui::backend::TestBackend> {
        Terminal::with_options(
            ratatui::backend::TestBackend::new(100, 24),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 100, 24)),
            },
        )
        .unwrap()
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(crossterm::event::KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn preview_session_closes_on_explicit_requests_only() {
        let mut terminal = preview_session_terminal();
        let mut session = PreviewSession::new(scope_fixture()).unwrap();
        session.draw(&mut terminal).unwrap();
        let selected = session.view.state.selected;
        for event in [
            key(KeyCode::Tab),
            key(KeyCode::Char('d')),
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 4,
                row: 6,
                modifiers: KeyModifiers::NONE,
            }),
            Event::Resize(80, 20),
            Event::FocusGained,
        ] {
            assert_eq!(session.handle(event, &mut terminal).unwrap(), None);
        }
        assert_ne!(session.view.state.selected, selected);
        assert!(session.view.state.details_visible);
        // The resized frame still draws after the viewport change.
        session.draw(&mut terminal).unwrap();
        assert_eq!(terminal.current_buffer_mut().area, Rect::new(0, 0, 80, 20));
        // Trace view can still be opened and dismissed without closing the preview.
        assert_eq!(
            session
                .handle(key(KeyCode::Char('v')), &mut terminal)
                .unwrap(),
            None
        );
        session.draw(&mut terminal).unwrap();
        assert_eq!(
            session.handle(key(KeyCode::Esc), &mut terminal).unwrap(),
            None
        );
        // Esc dismisses the details overlay before closing the preview session.
        assert_eq!(
            session.handle(key(KeyCode::Esc), &mut terminal).unwrap(),
            None
        );
        assert!(!session.view.state.details_visible);
        for closing in [
            key(KeyCode::Char('q')),
            key(KeyCode::Enter),
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            )),
            key(KeyCode::Esc),
        ] {
            assert_eq!(session.handle(closing, &mut terminal).unwrap(), Some(0));
        }
    }

    #[test]
    fn iteration_pip_titles_surface_nested_subagent_route_paths_and_decode_binding_keys() {
        let call = |owner: &str, binding: &str| ScopePathEntry::Call {
            call_id: ScopePathEntry::binding_key(owner, binding),
        };
        let parent_path = vec![
            call("agent", "body"),
            ScopePathEntry::Loop {
                loop_id: ScopePathEntry::binding_key("repeat", "body"),
                index: mf_telemetry::Count::try_from(0).unwrap(),
            },
            call("execute", "researcher"),
            call("agent", "body"),
            call("execute", "reviewer"),
        ];
        let runtime = vec![call("execute", "fact_checker"), call("turn", "body")];
        assert_eq!(
            iteration_pip_scope_label(&parent_path, &runtime),
            " · researcher → reviewer → fact_checker"
        );
        assert_eq!(iteration_pip_scope_label(&[], &[call("agent", "body")]), "");
        assert_eq!(
            format_scope_segment(&ScopePathEntry::binding_key("execute", "researcher")),
            "researcher"
        );
        assert_eq!(
            format_scope_segment(&ScopePathEntry::binding_key("agent", "body")),
            "agent"
        );
        assert_eq!(format_scope_segment("plain"), "plain");
    }

    #[test]
    fn batched_preview_and_supervise_events_handle_mouse_scroll_resize_cancel_and_exit() {
        let description = scope_fixture();
        let mut session = PreviewSession::new(description.clone()).unwrap();
        let mut terminal = preview_session_terminal();
        session.draw(&mut terminal).unwrap();

        let mut batcher = crate::input::InputBatcher::default();
        let base = Instant::now();
        let mut batch = Vec::new();
        for _ in 0..50 {
            batcher.accept(
                Event::Mouse(mouse(MouseEventKind::ScrollDown, 4, 6)),
                base,
                &mut batch,
            );
            batcher.accept(
                Event::Mouse(mouse(MouseEventKind::Moved, 4, 6)),
                base,
                &mut batch,
            );
        }
        batcher.accept(Event::Resize(90, 20), base, &mut batch);
        assert_eq!(
            session.handle_batch(&mut batch, &mut terminal).unwrap(),
            None
        );
        assert_eq!(session.view.state.offset.1, 2);

        batcher.accept(key(KeyCode::Char('q')), base, &mut batch);
        assert_eq!(
            session.handle_batch(&mut batch, &mut terminal).unwrap(),
            Some(0)
        );

        let mut view = ObservationView::new(&description).unwrap();
        let reader = ObservationReader::detached(description, RunId::new()).unwrap();
        let mut events = vec![
            Event::Mouse(mouse(MouseEventKind::ScrollDown, 4, 6)),
            Event::Resize(88, 22),
            key(KeyCode::Char('j')),
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            )),
        ];
        assert_eq!(
            handle_supervise_events(&mut events, &mut view, &reader, false, &mut terminal).unwrap(),
            SuperviseControl::Cancel
        );
        assert_eq!(terminal.current_buffer_mut().area, Rect::new(0, 0, 88, 22));

        let mut exit_events = vec![key(KeyCode::Char('q'))];
        assert_eq!(
            handle_supervise_events(&mut exit_events, &mut view, &reader, true, &mut terminal)
                .unwrap(),
            SuperviseControl::Exit
        );
        let mut empty = Vec::new();
        assert_eq!(
            handle_supervise_events(&mut empty, &mut view, &reader, false, &mut terminal).unwrap(),
            SuperviseControl::Continue
        );
    }

    #[test]
    fn render_frame_covers_iteration_item_static_body_call_and_loop_pass_headers() {
        use crate::state::{IterationEvent, IterationRecord, LoopPassObservation, SessionState};
        use mf_telemetry::{event::ScopePathEntry, iteration::IterationContext};

        let render = |view: &mut ObservationView,
                      reader: &ObservationReader,
                      snapshot: &StateSnapshot| {
            let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(220, 24)).unwrap();
            terminal
                .draw(|frame| {
                    render_frame(
                        frame,
                        frame.area(),
                        &view.root,
                        &view.pip_layout,
                        &view.description,
                        snapshot,
                        &CaptureView::default(),
                        Duration::from_secs(1),
                        &mut view.state,
                        reader,
                        None,
                        Presentation::Live,
                    );
                })
                .unwrap();
            buffer_text(terminal.backend().buffer())
        };

        let description = edge_flow_fixture();
        let reader = ObservationReader::detached(description.clone(), RunId::new()).unwrap();
        let mut view = ObservationView::new(&description).unwrap();
        view.expand_all_bodies();

        // Inside an iteration body with no retained iteration items.
        let each_path = vec!["A".to_owned(), "each".to_owned()];
        view.state.selected = view
            .root
            .display_index_for_scoped_node(&each_path, "invoke")
            .unwrap();
        view.state.sync_scope(&view.root);
        let empty_snapshot = SessionState::new(description.clone(), RunId::new())
            .unwrap()
            .snapshot();
        let static_screen = render(&mut view, &reader, &empty_snapshot);
        assert!(
            static_screen.contains("No retained iteration item records"),
            "{static_screen}"
        );

        // Inside an iteration body with an observed iteration item.
        let mut session = SessionState::new(description.clone(), RunId::new()).unwrap();
        let count = |value| Count::try_from(value).unwrap();
        session
            .apply_iteration(IterationRecord {
                context: IterationContext {
                    invocation: count(1),
                    index: count(3),
                    sequence: count(1),
                    elapsed_ns: count(1),
                    iteration_path: each_path.clone(),
                    body_path: each_path,
                    parent_path: vec![ScopePathEntry::Call {
                        call_id: "A".into(),
                    }],
                    parent_stream_invocation: None,
                },
                event: IterationEvent::ItemStarted,
                correlation: None,
            })
            .unwrap();
        let item_snapshot = session.snapshot();
        let item_screen = render(&mut view, &reader, &item_snapshot);
        assert!(
            item_screen.contains("Item: 3  |  Iteration invocation: 1"),
            "{item_screen}"
        );

        // Inside a Call scope with a stream invocation owner.
        view.state.selected = view
            .root
            .display_index_for_scoped_node(&["A".to_owned()], "leaf")
            .unwrap();
        view.state.sync_scope(&view.root);
        let mut call_snapshot = empty_snapshot;
        call_snapshot.loop_passes.push(LoopPassObservation {
            path: vec![LoopPathEntry::Call {
                call_id: "A".into(),
            }],
            nodes: vec![],
            started: true,
            outcome: None,
            interrupted: false,
            stream_invocation: Some(5),
            compact_statuses: vec![],
        });
        let call_screen = render(&mut view, &reader, &call_snapshot);
        assert!(
            call_screen.contains("Invocation: 5  |  Call"),
            "{call_screen}"
        );

        // Inside a Loop scope without a stream invocation owner.
        let loop_desc = scope_fixture();
        let loop_reader = ObservationReader::detached(loop_desc.clone(), RunId::new()).unwrap();
        let mut loop_view = ObservationView::new(&loop_desc).unwrap();
        loop_view.expand_all_bodies();
        loop_view.state.selected = loop_view
            .root
            .display_index_for_scoped_node(&["first".to_owned()], "source")
            .unwrap();
        loop_view.state.sync_scope(&loop_view.root);
        let mut loop_snapshot = SessionState::new(loop_desc, RunId::new())
            .unwrap()
            .snapshot();
        loop_snapshot.loop_passes.push(LoopPassObservation {
            path: vec![LoopPathEntry::Loop {
                loop_id: "first".into(),
                index: count(2),
            }],
            nodes: vec![],
            started: true,
            outcome: None,
            interrupted: false,
            stream_invocation: None,
            compact_statuses: vec![],
        });
        let loop_screen = render(&mut loop_view, &loop_reader, &loop_snapshot);
        assert!(loop_screen.contains("Pass: 2"), "{loop_screen}");
    }

    #[test]
    fn render_observation_in_area_renders_expanded_and_collapsed_cluster_and_llm_details() {
        let cluster_fixture = |collapsed: bool| WorkflowDescription {
            order_edges: Vec::new(),
            version: WorkflowDescriptionVersion::V2026_11_11,
            workflow_id: WorkflowId::try_from(format!("sha256:{}", "b".repeat(64))).unwrap(),
            nodes: vec![
                NodeDescription {
                    id: "llm".into(),
                    kind: "builtin.llm".into(),
                },
                NodeDescription {
                    id: "after".into(),
                    kind: "fixture.task".into(),
                },
            ],
            data_edges: Vec::new(),
            control_edges: Vec::new(),
            execution_order: vec!["llm".into(), "after".into()],
            execution: Some(ExecutionDescription {
                mode: ExecutionMode::Single,
            }),
            loop_bodies: Vec::new(),
            clusters: vec![ClusterDescription {
                label: "Model Cluster".into(),
                annotation: "LLM steps".into(),
                nodes: vec!["llm".into(), "after".into()],
                collapsed,
            }],
        };

        // Expanded cluster with builtin.llm selected exercises cluster header + LLM call details.
        let expanded = cluster_fixture(false);
        let reader = ObservationReader::detached(expanded.clone(), RunId::new()).unwrap();
        let mut view = ObservationView::new(&expanded).unwrap();
        view.state.details_visible = true;
        view.state.selected = view.root.display_index_for_scoped_node(&[], "llm").unwrap();
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| {
                view.render_observation_in_area(
                    frame,
                    frame.area(),
                    &reader,
                    &CaptureView::default(),
                    Duration::from_secs(1),
                    None,
                    Presentation::Live,
                );
            })
            .unwrap();
        let expanded_screen = buffer_text(terminal.backend().buffer());
        assert!(
            expanded_screen.contains("Cluster: Model Cluster"),
            "{expanded_screen}"
        );
        assert!(expanded_screen.contains("Members: 2"), "{expanded_screen}");

        // Collapsed cluster exercises collapsed_cluster_details branch.
        let collapsed = cluster_fixture(true);
        let reader = ObservationReader::detached(collapsed.clone(), RunId::new()).unwrap();
        let mut view = ObservationView::new(&collapsed).unwrap();
        view.state.details_visible = true;
        view.state.selected = 0;
        assert!(view.root.is_collapsed_cluster(0));
        terminal
            .draw(|frame| {
                view.render_observation_in_area(
                    frame,
                    frame.area(),
                    &reader,
                    &CaptureView::default(),
                    Duration::ZERO,
                    None,
                    Presentation::Preview,
                );
            })
            .unwrap();
        let collapsed_screen = buffer_text(terminal.backend().buffer());
        assert!(
            collapsed_screen.contains("Model Cluster"),
            "{collapsed_screen}"
        );
    }

    #[test]
    fn observation_view_supports_viewport_selection_right_click_and_copy_keys() {
        use std::sync::{Arc, Mutex};

        struct RecordingClip(Arc<Mutex<Vec<String>>>);
        impl Clipboard for RecordingClip {
            fn copy(&mut self, text: &str) -> Result<(), crate::clipboard::ClipboardError> {
                self.0.lock().unwrap().push(text.to_owned());
                Ok(())
            }
        }

        let description = router_fixture();
        let reader = ObservationReader::detached(description.clone(), RunId::new()).unwrap();
        let mut view = ObservationView::new(&description).unwrap();
        let copied = Arc::new(Mutex::new(Vec::new()));
        view.clipboard = Box::new(RecordingClip(Arc::clone(&copied)));
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();

        view.draw_observation(
            &mut terminal,
            &reader,
            &CaptureView::default(),
            Duration::ZERO,
            None,
            Presentation::Preview,
        )
        .unwrap();

        // Footer row 22 starts with "Description: static".
        let row = 22u16;
        view.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 0, row));
        view.handle_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 10, row));
        view.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 10, row));
        assert!(view.selection.has_selection());

        // Right-click copies selection and shows notice in footer.
        view.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Right), 5, row));
        assert_eq!(copied.lock().unwrap().as_slice(), ["Description"]);
        assert_eq!(
            view.state.copy_notice.as_deref(),
            Some("Copied selection (11 chars)")
        );

        view.draw_observation(
            &mut terminal,
            &reader,
            &CaptureView::default(),
            Duration::ZERO,
            None,
            Presentation::Preview,
        )
        .unwrap();
        let screen = buffer_text(terminal.backend().buffer());
        assert!(screen.contains("Copied selection (11 chars)"), "{screen}");

        // Ctrl+Y, plain 'y', and Esc handle copy and clear without exiting.
        assert!(view.handle_copy_key(&crossterm::event::KeyEvent::new(
            KeyCode::Char('y'),
            KeyModifiers::CONTROL,
        )));
        assert_eq!(copied.lock().unwrap().len(), 2);
        assert!(view.handle_copy_key(&crossterm::event::KeyEvent::new(
            KeyCode::Char('y'),
            KeyModifiers::NONE,
        )));
        assert_eq!(copied.lock().unwrap().len(), 3);

        // Traces view renders the copy_notice badge on the top-right row.
        view.state.traces.visible = true;
        view.draw_observation(
            &mut terminal,
            &reader,
            &CaptureView::default(),
            Duration::ZERO,
            None,
            Presentation::Preview,
        )
        .unwrap();
        let traces_screen = buffer_text(terminal.backend().buffer());
        assert!(
            traces_screen.contains("Copied selection (11 chars)"),
            "{traces_screen}"
        );

        // PreviewSession::handle and handle_supervise_events honor active copy keys.
        let mut preview = PreviewSession::new(description.clone()).unwrap();
        preview.view.clipboard = Box::new(RecordingClip(Arc::clone(&copied)));
        preview.draw(&mut terminal).unwrap();
        preview
            .handle(
                Event::Mouse(mouse(MouseEventKind::Down(MouseButton::Left), 0, row)),
                &mut terminal,
            )
            .unwrap();
        preview
            .handle(
                Event::Mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 5, row)),
                &mut terminal,
            )
            .unwrap();
        preview
            .handle(
                Event::Mouse(mouse(MouseEventKind::Up(MouseButton::Left), 5, row)),
                &mut terminal,
            )
            .unwrap();
        assert_eq!(
            preview
                .handle(
                    Event::Key(crossterm::event::KeyEvent::new(
                        KeyCode::Char('c'),
                        KeyModifiers::CONTROL,
                    )),
                    &mut terminal,
                )
                .unwrap(),
            None
        );
        assert_eq!(copied.lock().unwrap().len(), 4);

        let mut events = vec![Event::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('y'),
            KeyModifiers::CONTROL,
        ))];
        assert_eq!(
            handle_supervise_events(&mut events, &mut preview.view, &reader, true, &mut terminal)
                .unwrap(),
            SuperviseControl::Continue
        );
        assert_eq!(copied.lock().unwrap().len(), 5);

        assert!(view.handle_copy_key(&crossterm::event::KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE,
        )));
        assert!(!view.selection.has_selection());
        assert!(!view.copy_selection());
    }
}
