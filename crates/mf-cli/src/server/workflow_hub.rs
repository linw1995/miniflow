//! Multi-run workflow service coordinator for `mf run <exe> --serve` and `--tui`.

use crate::server::observation::{DEFAULT_MAX_OBSERVATION_BYTES, ObservationBuffer, unix_ms};
use mf_protocol::{
    ErrorCode, ErrorReply, GlobalEvent, ObservationRunInfo, ObservationStream, ObservationTarget,
    PROTOCOL_VERSION, ReloadDisposition, ReloadReply, ServerInfo, ServerMode, WsServerMessage,
    workflow::{
        ConfiguredPort, RunEvent, RunOutputReply, RunState, RunSummary, StartRunRequest,
        WorkflowServerInfo,
    },
};
use mf_runtime::{MAX_WORKFLOW_INPUT_BYTES, WorkflowArguments, WorkflowInputSchema};
use mf_telemetry::identity::RunId;
use mf_tui::{
    run::{LocalOutcome, LocalRun, RunError, RunOptions},
    runner::{PreparedRunner, RunnerError},
};
use snafu::{ResultExt, Snafu, ensure};
use std::{
    collections::{BTreeMap, VecDeque},
    io::Write,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::sync::broadcast;

const MAX_REMOTE_OUTPUT_BYTES: usize = 1024 * 1024;
const LOCAL_SPOOL_LIMIT: u64 = 256 * 1024 * 1024;
const DEFAULT_MAX_CONCURRENT_RUNS: usize = 4;
const DEFAULT_MAX_RETAINED_RUNS: usize = 32;

#[derive(Debug, Snafu)]
pub enum WorkflowHubError {
    #[snafu(transparent)]
    Runner { source: RunnerError },
    #[snafu(transparent)]
    Run { source: RunError },
    #[snafu(transparent)]
    Inputs {
        source: mf_runtime::WorkflowInputError,
    },
    #[snafu(display("could not encode workflow metadata: {source}"))]
    Json { source: serde_json::Error },
    #[snafu(display("could not write private run input file: {source}"))]
    InputFile { source: std::io::Error },
    #[snafu(display("workflow service cannot supply workflow stdin; provide source parameters"))]
    StdinUnsupported,
    #[snafu(display("maximum concurrent runs ({limit}) reached"))]
    Capacity { limit: usize },
    #[snafu(display("run `{run_id}` not found"))]
    RunNotFound { run_id: String },
    #[snafu(display("workflow service is closed"))]
    Closed,
}

impl WorkflowHubError {
    pub fn to_reply(&self) -> (axum::http::StatusCode, ErrorReply) {
        use axum::http::StatusCode;
        let (status, code) = match self {
            Self::RunNotFound { .. } => (StatusCode::NOT_FOUND, ErrorCode::NotFound),
            Self::Capacity { .. } => (StatusCode::TOO_MANY_REQUESTS, ErrorCode::CapacityExceeded),
            Self::Closed => (StatusCode::SERVICE_UNAVAILABLE, ErrorCode::Closed),
            Self::Inputs { .. } | Self::StdinUnsupported => {
                (StatusCode::BAD_REQUEST, ErrorCode::BadRequest)
            }
            _ => (StatusCode::INTERNAL_SERVER_ERROR, ErrorCode::Internal),
        };
        (
            status,
            ErrorReply {
                code,
                message: self.to_string(),
            },
        )
    }
}

#[derive(Clone, Debug)]
pub struct WorkflowHubConfig {
    pub executable: PathBuf,
    pub run_options: RunOptions,
    pub max_concurrent_runs: usize,
    pub max_retained_runs: usize,
    pub max_observation_bytes: usize,
}

impl WorkflowHubConfig {
    pub fn new(executable: PathBuf, run_options: RunOptions) -> Self {
        Self {
            executable,
            run_options,
            max_concurrent_runs: DEFAULT_MAX_CONCURRENT_RUNS,
            max_retained_runs: DEFAULT_MAX_RETAINED_RUNS,
            max_observation_bytes: DEFAULT_MAX_OBSERVATION_BYTES,
        }
    }
}

struct LoadedWorkflow {
    runner: PreparedRunner,
    defaults: WorkflowArguments,
    description_json: serde_json::Value,
    input_schema_json: serde_json::Value,
}

impl LoadedWorkflow {
    fn load(executable: &Path, options: &RunOptions) -> Result<Self, WorkflowHubError> {
        let runner = PreparedRunner::load(executable, LOCAL_SPOOL_LIMIT)?;
        let schema = &runner.manifest().descriptor.input_schema;
        // Server startup may supply partial defaults; required ports are enforced per run.
        let mut optional_schema = schema.clone();
        for ports in optional_schema.inputs.values_mut() {
            for spec in ports.values_mut() {
                spec.required = false;
            }
        }
        let defaults = options.parsed_workflow_arguments(&optional_schema)?;
        let description_json = serde_json::to_value(runner.description()).context(JsonSnafu)?;
        let input_schema_json = serde_json::to_value(schema).context(JsonSnafu)?;
        Ok(Self {
            runner,
            defaults,
            description_json,
            input_schema_json,
        })
    }
}

struct RunOutputData {
    stdout: String,
    stderr: String,
    stdout_truncated: bool,
    stderr_truncated: bool,
    capture_error: Option<String>,
    full_outcome: Option<LocalOutcome>,
}

struct RunSlot {
    summary: Mutex<RunSummary>,
    output: Mutex<RunOutputData>,
    observation: ObservationBuffer,
    cancel: Arc<AtomicBool>,
    started: Instant,
}

struct RunsState {
    closed: bool,
    runs: BTreeMap<String, Arc<RunSlot>>,
    order: VecDeque<String>,
    workers: Vec<JoinHandle<()>>,
}

pub struct WorkflowHub {
    config: WorkflowHubConfig,
    loaded: RwLock<Arc<LoadedWorkflow>>,
    state: Mutex<RunsState>,
    events: broadcast::Sender<WsServerMessage>,
}

impl WorkflowHub {
    pub fn open(config: WorkflowHubConfig) -> Result<Arc<Self>, WorkflowHubError> {
        let loaded = LoadedWorkflow::load(&config.executable, &config.run_options)?;
        let (events, _) = broadcast::channel(256);
        Ok(Arc::new(Self {
            config,
            loaded: RwLock::new(Arc::new(loaded)),
            state: Mutex::new(RunsState {
                closed: false,
                runs: BTreeMap::new(),
                order: VecDeque::new(),
                workers: Vec::new(),
            }),
            events,
        }))
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<WsServerMessage> {
        self.events.subscribe()
    }

    pub fn server_info(&self) -> ServerInfo {
        let loaded = self.loaded.read().expect("loaded workflow lock");
        let schema = &loaded.runner.manifest().descriptor.input_schema;
        let workflow_name = self
            .config
            .executable
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        ServerInfo {
            protocol_version: PROTOCOL_VERSION,
            mode: ServerMode::Workflow,
            workflow_name,
            workflow_id: loaded.runner.description().workflow_id.to_string(),
            description: loaded.description_json.clone(),
            workflow: Some(WorkflowServerInfo {
                input_schema: loaded.input_schema_json.clone(),
                configured_ports: redacted_ports(schema, &loaded.defaults, true),
                max_concurrent_runs: self.config.max_concurrent_runs,
                streaming: loaded.runner.is_streaming(),
            }),
            chat: None,
        }
    }

    pub fn list_runs(&self) -> Vec<RunSummary> {
        let state = self.state.lock().expect("runs state lock");
        state
            .order
            .iter()
            .rev()
            .filter_map(|id| state.runs.get(id))
            .map(|slot| slot.summary_snapshot())
            .collect()
    }

    pub fn get_run(&self, run_id: &str) -> Result<RunSummary, WorkflowHubError> {
        let state = self.state.lock().expect("runs state lock");
        let slot = state.runs.get(run_id).ok_or_else(|| {
            RunNotFoundSnafu {
                run_id: run_id.to_owned(),
            }
            .build()
        })?;
        Ok(slot.summary_snapshot())
    }

    pub fn get_run_output(&self, run_id: &str) -> Result<RunOutputReply, WorkflowHubError> {
        let state = self.state.lock().expect("runs state lock");
        let slot = state.runs.get(run_id).ok_or_else(|| {
            RunNotFoundSnafu {
                run_id: run_id.to_owned(),
            }
            .build()
        })?;
        let output = slot.output.lock().expect("run output lock");
        Ok(RunOutputReply {
            run_id: run_id.to_owned(),
            stdout: output.stdout.clone(),
            stderr: output.stderr.clone(),
            stdout_truncated: output.stdout_truncated,
            stderr_truncated: output.stderr_truncated,
            capture_error: output.capture_error.clone(),
        })
    }

    pub fn observation_buffer(&self, run_id: &str) -> Option<ObservationBuffer> {
        let state = self.state.lock().expect("runs state lock");
        state.runs.get(run_id).map(|slot| slot.observation.clone())
    }

    pub fn observation_info(&self, run_id: &str) -> Option<ObservationRunInfo> {
        self.observation_buffer(run_id).map(|buf| buf.info())
    }

    /// Take the raw `LocalOutcome` retained for a local `mf run --tui` launch after completion.
    pub fn take_full_outcome(&self, run_id: &str) -> Option<LocalOutcome> {
        let state = self.state.lock().expect("runs state lock");
        let slot = state.runs.get(run_id)?;
        slot.output
            .lock()
            .expect("run output lock")
            .full_outcome
            .take()
    }

    pub fn start_run(
        self: &Arc<Self>,
        request: StartRunRequest,
        retain_full_outcome: bool,
    ) -> Result<RunSummary, WorkflowHubError> {
        let loaded = Arc::clone(&self.loaded.read().expect("loaded workflow lock"));
        let schema = &loaded.runner.manifest().descriptor.input_schema;
        let merged = merge_arguments(&loaded.defaults, &request.inputs, schema)?;
        let resolved =
            mf_runtime::resolve_workflow_inputs(schema, &merged, |name| std::env::var_os(name))?;
        ensure!(
            schema.stdin_owner(&resolved)?.is_none(),
            StdinUnsupportedSnafu
        );
        let arg_file = write_argument_file(&resolved)?;

        let run_id = RunId::new();
        let run_id_str = run_id.to_string();
        let redacted_inputs = redacted_ports(schema, &merged, false);

        let observation = ObservationBuffer::new(
            ObservationTarget::Run {
                run_id: run_id_str.clone(),
            },
            run_id_str.clone(),
            loaded.runner.description().workflow_id.to_string(),
            loaded.description_json.clone(),
            self.config.max_observation_bytes,
        );

        let mut command = Command::new(loaded.runner.executable());
        for _ in 0..self.config.run_options.verbose.min(3) {
            command.arg("--verbose");
        }
        if let Some(file) = &arg_file {
            command.arg("--inputs-file").arg(file.path());
        }

        let summary = RunSummary {
            run_id: run_id_str.clone(),
            workflow_id: loaded.runner.description().workflow_id.to_string(),
            state: RunState::Running,
            created_at_ms: unix_ms(),
            finished_at_ms: None,
            elapsed_ms: 0,
            exit_code: None,
            signal: None,
            inputs: redacted_inputs,
            error: None,
            capture_error: None,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let slot = Arc::new(RunSlot {
            summary: Mutex::new(summary.clone()),
            output: Mutex::new(RunOutputData {
                stdout: String::new(),
                stderr: String::new(),
                stdout_truncated: false,
                stderr_truncated: false,
                capture_error: None,
                full_outcome: None,
            }),
            observation: observation.clone(),
            cancel: Arc::clone(&cancel),
            started: Instant::now(),
        });

        {
            let mut state = self.state.lock().expect("runs state lock");
            ensure!(!state.closed, ClosedSnafu);
            for handle in state.workers.extract_if(.., |h| h.is_finished()) {
                let _ = handle.join();
            }
            let active_count = state
                .runs
                .values()
                .filter(|existing| !existing.summary.lock().unwrap().state.is_terminal())
                .count();
            ensure!(
                active_count < self.config.max_concurrent_runs,
                CapacitySnafu {
                    limit: self.config.max_concurrent_runs
                }
            );
            let local_run = LocalRun::start_with_tap(
                command,
                loaded.runner.description().clone(),
                run_id,
                LOCAL_SPOOL_LIMIT,
                Some(observation.tap()),
            )?;

            state.runs.insert(run_id_str.clone(), Arc::clone(&slot));
            state.order.push_back(run_id_str.clone());
            evict_retained_runs(&mut state, self.config.max_retained_runs);

            let hub = Arc::clone(self);
            let worker_slot = Arc::clone(&slot);
            let worker_id = run_id_str.clone();
            let handle = thread::Builder::new()
                .name(format!("mf-wf-run-{run_id}"))
                .spawn(move || {
                    // Keep the temporary input file alive until the child exits.
                    let _arg_file = arg_file;
                    supervise_run(hub, worker_id, worker_slot, local_run, retain_full_outcome);
                })
                .context(InputFileSnafu)?;
            state.workers.push(handle);
        }

        let _ = self.events.send(WsServerMessage::RunEvent {
            event: RunEvent::Created {
                run: summary.clone(),
            },
        });
        Ok(summary)
    }

    pub fn cancel_run(&self, run_id: &str) -> Result<RunSummary, WorkflowHubError> {
        let slot = {
            let state = self.state.lock().expect("runs state lock");
            state.runs.get(run_id).cloned().ok_or_else(|| {
                RunNotFoundSnafu {
                    run_id: run_id.to_owned(),
                }
                .build()
            })?
        };
        slot.cancel.store(true, Ordering::Release);
        Ok(slot.summary_snapshot())
    }

    pub fn reload(&self) -> Result<ReloadReply, WorkflowHubError> {
        let loaded = LoadedWorkflow::load(&self.config.executable, &self.config.run_options)?;
        *self.loaded.write().expect("loaded workflow lock") = Arc::new(loaded);
        let server = self.server_info();
        let _ = self.events.send(WsServerMessage::GlobalEvent {
            event: GlobalEvent::WorkflowReloaded {
                server: Box::new(server.clone()),
                warning: None,
            },
        });
        Ok(ReloadReply {
            disposition: ReloadDisposition::Completed,
            server: Some(Box::new(server)),
            warning: None,
        })
    }

    pub fn shutdown(&self) {
        let workers = {
            let mut state = self.state.lock().expect("runs state lock");
            if state.closed {
                return;
            }
            state.closed = true;
            for slot in state.runs.values() {
                slot.cancel.store(true, Ordering::Release);
            }
            std::mem::take(&mut state.workers)
        };
        for worker in workers {
            let _ = worker.join();
        }
    }
}

impl RunSlot {
    fn summary_snapshot(&self) -> RunSummary {
        let mut summary = self.summary.lock().expect("run summary lock").clone();
        if !summary.state.is_terminal() {
            summary.elapsed_ms = self.started.elapsed().as_millis() as u64;
        }
        summary
    }
}

fn supervise_run(
    hub: Arc<WorkflowHub>,
    run_id: String,
    slot: Arc<RunSlot>,
    mut run: LocalRun,
    retain_full_outcome: bool,
) {
    let mut last_stderr_len = 0usize;
    let outcome = loop {
        if slot.cancel.load(Ordering::Acquire) {
            run.cancel();
        }
        let capture = run.observation().capture_view();
        if capture.stderr_tail.len() > last_stderr_len {
            let delta = capture.stderr_tail[last_stderr_len..].to_owned();
            last_stderr_len = capture.stderr_tail.len();
            slot.observation
                .push_output(ObservationStream::Stderr, delta.clone());
            let _ = hub.events.send(WsServerMessage::RunEvent {
                event: RunEvent::Output {
                    run_id: run_id.clone(),
                    stream: ObservationStream::Stderr,
                    text: delta,
                },
            });
        }
        match run.poll() {
            Ok(Some(outcome)) => break Ok(outcome),
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(error) => break Err(error),
        }
    };

    let elapsed_ms = slot.started.elapsed().as_millis() as u64;
    let finished_at = unix_ms();

    let final_summary = match outcome {
        Ok(outcome) => {
            let exit_code = outcome.status.code();
            let signal = outcome.status.signal();
            let final_state = if outcome.interrupted {
                RunState::Cancelled
            } else if outcome.status.success() && outcome.capture_error.is_none() {
                RunState::Succeeded
            } else {
                RunState::Failed
            };
            if outcome.stderr.len() > last_stderr_len {
                let delta = outcome.stderr[last_stderr_len..].to_owned();
                slot.observation
                    .push_output(ObservationStream::Stderr, delta.clone());
                let _ = hub.events.send(WsServerMessage::RunEvent {
                    event: RunEvent::Output {
                        run_id: run_id.clone(),
                        stream: ObservationStream::Stderr,
                        text: delta,
                    },
                });
            }
            let (stdout_text, stdout_truncated) =
                bounded_lossy_utf8(&outcome.stdout, MAX_REMOTE_OUTPUT_BYTES);
            let (stderr_text, stderr_truncated) =
                bounded_str(&outcome.stderr, MAX_REMOTE_OUTPUT_BYTES);
            if !stdout_text.is_empty() {
                slot.observation
                    .push_output(ObservationStream::Stdout, stdout_text.clone());
            }
            let capture_error = outcome.capture_error.clone();
            {
                let mut out = slot.output.lock().expect("run output lock");
                out.stdout = stdout_text;
                out.stderr = stderr_text;
                out.stdout_truncated = stdout_truncated;
                out.stderr_truncated = stderr_truncated;
                out.capture_error = capture_error.clone();
                if retain_full_outcome {
                    out.full_outcome = Some(outcome);
                }
            }
            slot.observation
                .mark_finished(exit_code, signal, elapsed_ms, capture_error.clone());

            let mut summary = slot.summary.lock().expect("run summary lock");
            summary.state = final_state;
            summary.finished_at_ms = Some(finished_at);
            summary.elapsed_ms = elapsed_ms;
            summary.exit_code = exit_code;
            summary.signal = signal;
            summary.capture_error = capture_error;
            summary.clone()
        }
        Err(error) => {
            let message = error.to_string();
            slot.observation
                .mark_finished(None, None, elapsed_ms, Some(message.clone()));
            let mut summary = slot.summary.lock().expect("run summary lock");
            summary.state = RunState::Failed;
            summary.finished_at_ms = Some(finished_at);
            summary.elapsed_ms = elapsed_ms;
            summary.error = Some(message);
            summary.clone()
        }
    };

    let _ = hub.events.send(WsServerMessage::RunEvent {
        event: RunEvent::Finished { run: final_summary },
    });
}

fn evict_retained_runs(state: &mut RunsState, limit: usize) {
    while state.order.len() > limit {
        let Some(pos) = state.order.iter().position(|id| {
            state
                .runs
                .get(id)
                .is_some_and(|slot| slot.summary.lock().unwrap().state.is_terminal())
        }) else {
            break;
        };
        if let Some(evicted) = state.order.remove(pos) {
            state.runs.remove(&evicted);
        }
    }
}

fn merge_arguments(
    defaults: &WorkflowArguments,
    overrides: &serde_json::Map<String, serde_json::Value>,
    schema: &WorkflowInputSchema,
) -> Result<WorkflowArguments, WorkflowHubError> {
    let mut merged = defaults.clone();
    if !overrides.is_empty() {
        let bytes = serde_json::to_vec(overrides).context(JsonSnafu)?;
        let parsed = WorkflowArguments::from_json(&bytes)?;
        schema.validate_values(&parsed)?;
        for (key, value) in parsed.0 {
            merged.0.insert(key, value);
        }
    }
    schema.validate_values(&merged)?;
    Ok(merged)
}

fn write_argument_file(
    arguments: &WorkflowArguments,
) -> Result<Option<tempfile::NamedTempFile>, WorkflowHubError> {
    if arguments.0.is_empty() {
        return Ok(None);
    }
    let bytes = serde_json::to_vec(arguments).context(mf_runtime::WorkflowInputJsonSnafu)?;
    if bytes.len() > MAX_WORKFLOW_INPUT_BYTES {
        mf_runtime::WorkflowInputTooLargeSnafu {
            limit: MAX_WORKFLOW_INPUT_BYTES,
        }
        .fail()?;
    }
    let mut file = tempfile::NamedTempFile::new().context(InputFileSnafu)?;
    file.write_all(&bytes)
        .and_then(|()| file.flush())
        .context(InputFileSnafu)?;
    Ok(Some(file))
}

fn redacted_ports(
    schema: &WorkflowInputSchema,
    arguments: &WorkflowArguments,
    include_env_presence: bool,
) -> Vec<ConfiguredPort> {
    let mut ports = Vec::new();
    for (node, node_ports) in &schema.inputs {
        for (port, spec) in node_ports {
            let name = format!("{node}.{port}");
            let explicit = arguments.0.get(&name);
            let env_present = include_env_presence
                && spec
                    .binding
                    .env
                    .as_deref()
                    .is_some_and(|env| std::env::var_os(env).is_some());
            if explicit.is_none() && !env_present {
                continue;
            }
            let secret = spec.binding.secret;
            let value = if secret {
                None
            } else {
                explicit.and_then(|v| serde_json::to_value(v).ok())
            };
            ports.push(ConfiguredPort {
                name,
                secret,
                value,
            });
        }
    }
    ports
}

fn bounded_lossy_utf8(bytes: &[u8], limit: usize) -> (String, bool) {
    if bytes.len() <= limit {
        (String::from_utf8_lossy(bytes).into_owned(), false)
    } else {
        (String::from_utf8_lossy(&bytes[..limit]).into_owned(), true)
    }
}

fn bounded_str(text: &str, limit: usize) -> (String, bool) {
    if text.len() <= limit {
        (text.to_owned(), false)
    } else {
        let mut end = limit;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        (text[..end].to_owned(), true)
    }
}
