//! Multi-run workflow service coordinator for `mf run <exe> --serve` and `--tui`.

use crate::server::{
    actor_hub::{ActorHub, ActorHubError},
    observation::{DEFAULT_MAX_OBSERVATION_BYTES, ObservationBuffer, unix_ms},
    observation_store::{FinishedObservationRun, ObservationStore, StartedObservationRun},
};
use mf_protocol::{
    ErrorCode, ErrorReply, GlobalEvent, ObservationRunInfo, ObservationStream, ObservationTarget,
    PROTOCOL_VERSION, ReloadDisposition, ReloadReply, ServerInfo, ServerMode, WsServerMessage,
    workflow::{
        ConfiguredPort, RestartPolicy, RunEvent, RunOutputReply, RunState, RunSummary,
        StartRunRequest, WorkflowServerInfo,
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
        Arc, Condvar, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::sync::broadcast;

const LOCAL_SPOOL_LIMIT: u64 = 256 * 1024 * 1024;
const DEFAULT_MAX_CONCURRENT_RUNS: usize = 4;
const DEFAULT_MAX_RETAINED_RUNS: usize = 32;
pub const DEFAULT_RESTART_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
pub const DEFAULT_RESTART_MAX_BACKOFF: Duration = Duration::from_secs(60);
pub const DEFAULT_RESTART_BACKOFF_RESET_AFTER: Duration = Duration::from_secs(60);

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
    #[snafu(transparent)]
    ActorHub { source: ActorHubError },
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
    pub autostart: bool,
    pub restart_policy: RestartPolicy,
    pub restart_initial_backoff: Duration,
    pub restart_max_backoff: Duration,
    pub restart_backoff_reset_after: Duration,
    pub flow_name: Option<String>,
    pub event_sink: Option<broadcast::Sender<WsServerMessage>>,
    pub observation_store: Option<Arc<ObservationStore>>,
    pub actor_hub: Option<Arc<ActorHub>>,
}

impl WorkflowHubConfig {
    pub fn new(executable: PathBuf, run_options: RunOptions) -> Self {
        Self {
            executable,
            run_options,
            max_concurrent_runs: DEFAULT_MAX_CONCURRENT_RUNS,
            max_retained_runs: DEFAULT_MAX_RETAINED_RUNS,
            max_observation_bytes: DEFAULT_MAX_OBSERVATION_BYTES,
            autostart: false,
            restart_policy: RestartPolicy::Never,
            restart_initial_backoff: DEFAULT_RESTART_INITIAL_BACKOFF,
            restart_max_backoff: DEFAULT_RESTART_MAX_BACKOFF,
            restart_backoff_reset_after: DEFAULT_RESTART_BACKOFF_RESET_AFTER,
            flow_name: None,
            event_sink: None,
            observation_store: None,
            actor_hub: None,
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

    fn validate_default_run(&self) -> Result<(), WorkflowHubError> {
        let schema = &self.runner.manifest().descriptor.input_schema;
        schema.validate_values(&self.defaults)?;
        let resolved = mf_runtime::resolve_workflow_inputs(schema, &self.defaults, |name| {
            std::env::var_os(name)
        })?;
        ensure!(
            schema.stdin_owner(&resolved)?.is_none(),
            StdinUnsupportedSnafu
        );
        Ok(())
    }
}

struct RunOutputData {
    stdout: String,
    stderr: String,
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

#[derive(Default)]
struct SupervisorState {
    generation: u64,
    active_run_id: Option<String>,
    restart_pending: bool,
    consecutive_restarts: u32,
}

struct RunsState {
    closed: bool,
    runs: BTreeMap<String, Arc<RunSlot>>,
    order: VecDeque<String>,
    workers: Vec<JoinHandle<()>>,
    supervisor: SupervisorState,
}

pub struct WorkflowHub {
    config: WorkflowHubConfig,
    loaded: RwLock<Arc<LoadedWorkflow>>,
    state: Mutex<RunsState>,
    supervisor_cv: Condvar,
    events: broadcast::Sender<WsServerMessage>,
}

impl WorkflowHub {
    pub fn open(config: WorkflowHubConfig) -> Result<Arc<Self>, WorkflowHubError> {
        let loaded = LoadedWorkflow::load(&config.executable, &config.run_options)?;
        if config.autostart {
            loaded.validate_default_run()?;
        }
        let (events, _) = broadcast::channel(256);
        Ok(Arc::new(Self {
            config,
            loaded: RwLock::new(Arc::new(loaded)),
            state: Mutex::new(RunsState {
                closed: false,
                runs: BTreeMap::new(),
                order: VecDeque::new(),
                workers: Vec::new(),
                supervisor: SupervisorState::default(),
            }),
            supervisor_cv: Condvar::new(),
            events,
        }))
    }

    pub fn autostart(&self) -> bool {
        self.config.autostart
    }

    pub fn restart_policy(&self) -> RestartPolicy {
        if self.config.autostart {
            self.config.restart_policy
        } else {
            RestartPolicy::Never
        }
    }

    pub fn executable(&self) -> &Path {
        &self.config.executable
    }

    pub fn observation_store(&self) -> Option<&Arc<ObservationStore>> {
        self.config.observation_store.as_ref()
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<WsServerMessage> {
        self.events.subscribe()
    }

    fn emit_event(&self, message: WsServerMessage) {
        if let Some(sink) = &self.config.event_sink
            && matches!(message, WsServerMessage::RunEvent { .. })
        {
            let _ = sink.send(message.clone());
        }
        let _ = self.events.send(message);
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
                autostart: self.config.autostart,
                restart_policy: self.restart_policy(),
            }),
            chat: None,
            flows: None,
        }
    }

    pub fn list_runs(&self) -> Vec<RunSummary> {
        let mut runs: Vec<RunSummary> = {
            let state = self.state.lock().expect("runs state lock");
            state
                .order
                .iter()
                .rev()
                .filter_map(|id| state.runs.get(id))
                .map(|slot| slot.summary_snapshot())
                .collect()
        };
        if let Some(store) = &self.config.observation_store
            && let Ok(persisted) = store
                .list_workflow_runs(self.config.flow_name.as_deref(), store.max_retained_runs())
        {
            let seen: std::collections::BTreeSet<String> =
                runs.iter().map(|run| run.run_id.clone()).collect();
            for run in persisted {
                if !seen.contains(&run.run_id) {
                    runs.push(run);
                }
            }
            runs.sort_by(|a, b| {
                b.created_at_ms
                    .cmp(&a.created_at_ms)
                    .then_with(|| a.run_id.cmp(&b.run_id))
            });
        }
        runs
    }

    pub fn get_run(&self, run_id: &str) -> Result<RunSummary, WorkflowHubError> {
        {
            let state = self.state.lock().expect("runs state lock");
            if let Some(slot) = state.runs.get(run_id) {
                return Ok(slot.summary_snapshot());
            }
        }
        if let Some(store) = &self.config.observation_store
            && let Ok(Some(summary)) =
                store.get_workflow_run(run_id, self.config.flow_name.as_deref())
        {
            return Ok(summary);
        }
        RunNotFoundSnafu {
            run_id: run_id.to_owned(),
        }
        .fail()
    }

    pub fn get_run_output(&self, run_id: &str) -> Result<RunOutputReply, WorkflowHubError> {
        {
            let state = self.state.lock().expect("runs state lock");
            if let Some(slot) = state.runs.get(run_id) {
                let output = slot.output.lock().expect("run output lock");
                return Ok(RunOutputReply {
                    run_id: run_id.to_owned(),
                    stdout: output.stdout.clone(),
                    stderr: output.stderr.clone(),
                    capture_error: output.capture_error.clone(),
                });
            }
        }
        if let Some(store) = &self.config.observation_store
            && let Ok(Some(output)) =
                store.get_workflow_run_output(run_id, self.config.flow_name.as_deref())
        {
            return Ok(output);
        }
        RunNotFoundSnafu {
            run_id: run_id.to_owned(),
        }
        .fail()
    }

    pub fn observation_buffer(&self, run_id: &str) -> Option<ObservationBuffer> {
        {
            let state = self.state.lock().expect("runs state lock");
            if let Some(slot) = state.runs.get(run_id) {
                return Some(slot.observation.clone());
            }
        }
        self.config
            .observation_store
            .as_ref()
            .and_then(|store| store.load_replay_data(run_id).ok().flatten())
            .map(|data| ObservationBuffer::from_persisted(data, self.config.max_observation_bytes))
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
        self.start_run_inner(request, retain_full_outcome, None)
            .map(|summary| summary.expect("unmanaged run always produces a summary"))
    }

    /// Start the supervised resident run if `autostart` is enabled and no managed run is active.
    pub fn start_autostart(self: &Arc<Self>) -> Result<Option<RunSummary>, WorkflowHubError> {
        if !self.config.autostart {
            return Ok(None);
        }
        let generation = {
            let mut state = self.state.lock().expect("runs state lock");
            ensure!(!state.closed, ClosedSnafu);
            if state.supervisor.active_run_id.is_some() || state.supervisor.restart_pending {
                return Ok(None);
            }
            state.supervisor.generation = state.supervisor.generation.saturating_add(1);
            state.supervisor.consecutive_restarts = 0;
            state.supervisor.generation
        };
        self.start_run_inner(StartRunRequest::default(), false, Some(generation))
    }

    fn start_run_inner(
        self: &Arc<Self>,
        request: StartRunRequest,
        retain_full_outcome: bool,
        managed_generation: Option<u64>,
    ) -> Result<Option<RunSummary>, WorkflowHubError> {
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

        let observation = ObservationBuffer::new_with_store(
            ObservationTarget::Run {
                run_id: run_id_str.clone(),
            },
            run_id_str.clone(),
            loaded.runner.description().workflow_id.to_string(),
            loaded.description_json.clone(),
            self.config.max_observation_bytes,
            self.config.observation_store.clone(),
        );

        let mut command = Command::new(loaded.runner.executable());
        for _ in 0..self.config.run_options.verbose.min(3) {
            command.arg("--verbose");
        }
        if let Some(file) = &arg_file {
            command.arg("--inputs-file").arg(file.path());
        }
        if let Some(actor_hub) = &self.config.actor_hub {
            actor_hub.prepare_command(
                &mut command,
                loaded.runner.executable(),
                &loaded.runner.manifest().descriptor.actor_bindings,
            )?;
        }

        let summary = RunSummary {
            run_id: run_id_str.clone(),
            flow: self.config.flow_name.clone(),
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
            if let Some(generation) = managed_generation
                && state.supervisor.generation != generation
            {
                return Ok(None);
            }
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
            // Persist the run row before starting the child so incoming OTLP frames satisfy FKs.
            if let Some(store) = &self.config.observation_store {
                let _ = store.record_run_started(&StartedObservationRun {
                    run_id: summary.run_id.clone(),
                    target: ObservationTarget::Run {
                        run_id: summary.run_id.clone(),
                    },
                    flow: summary.flow.clone(),
                    workflow_id: summary.workflow_id.clone(),
                    description: loaded.description_json.clone(),
                    started_at_ms: summary.created_at_ms,
                    inputs: summary.inputs.clone(),
                });
            }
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
            if managed_generation.is_some() {
                state.supervisor.active_run_id = Some(run_id_str.clone());
                state.supervisor.restart_pending = false;
            }

            let hub = Arc::clone(self);
            let worker_slot = Arc::clone(&slot);
            let worker_id = run_id_str.clone();
            let handle = thread::Builder::new()
                .name(format!("mf-wf-run-{run_id}"))
                .spawn(move || {
                    // Keep the temporary input file alive until the child exits.
                    let _arg_file = arg_file;
                    supervise_run(
                        hub,
                        worker_id,
                        worker_slot,
                        local_run,
                        retain_full_outcome,
                        managed_generation,
                    );
                })
                .context(InputFileSnafu)?;
            state.workers.push(handle);
        }

        self.emit_event(WsServerMessage::RunEvent {
            event: RunEvent::Created {
                run: summary.clone(),
            },
        });
        Ok(Some(summary))
    }

    pub fn cancel_run(&self, run_id: &str) -> Result<RunSummary, WorkflowHubError> {
        let slot = {
            let mut state = self.state.lock().expect("runs state lock");
            let slot = state.runs.get(run_id).cloned().ok_or_else(|| {
                RunNotFoundSnafu {
                    run_id: run_id.to_owned(),
                }
                .build()
            })?;
            slot.cancel.store(true, Ordering::Release);
            if state.supervisor.active_run_id.as_deref() == Some(run_id) {
                state.supervisor.generation = state.supervisor.generation.saturating_add(1);
                state.supervisor.restart_pending = false;
                self.supervisor_cv.notify_all();
            }
            slot
        };
        Ok(slot.summary_snapshot())
    }

    pub fn reload(self: &Arc<Self>) -> Result<ReloadReply, WorkflowHubError> {
        let loaded = LoadedWorkflow::load(&self.config.executable, &self.config.run_options)?;
        if self.config.autostart {
            loaded.validate_default_run()?;
        }
        *self.loaded.write().expect("loaded workflow lock") = Arc::new(loaded);
        if self.config.autostart {
            let restart_gen = {
                let mut state = self.state.lock().expect("runs state lock");
                ensure!(!state.closed, ClosedSnafu);
                state.supervisor.generation = state.supervisor.generation.saturating_add(1);
                let new_gen = state.supervisor.generation;
                state.supervisor.consecutive_restarts = 0;
                state.supervisor.restart_pending = false;
                if let Some(old_id) = state.supervisor.active_run_id.clone() {
                    if let Some(old_slot) = state.runs.get(&old_id) {
                        old_slot.cancel.store(true, Ordering::Release);
                    }
                    self.supervisor_cv.notify_all();
                    state = self
                        .supervisor_cv
                        .wait_while(state, |s| {
                            !s.closed
                                && s.supervisor.generation == new_gen
                                && s.supervisor.active_run_id.as_deref() == Some(old_id.as_str())
                        })
                        .expect("runs state lock");
                } else {
                    self.supervisor_cv.notify_all();
                }
                ensure!(!state.closed, ClosedSnafu);
                (state.supervisor.generation == new_gen).then_some(new_gen)
            };
            if let Some(generation) = restart_gen {
                self.start_run_inner(StartRunRequest::default(), false, Some(generation))?;
            }
        }
        let server = self.server_info();
        let _ = self.events.send(WsServerMessage::GlobalEvent {
            event: GlobalEvent::WorkflowReloaded {
                flow: self.config.flow_name.clone(),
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
            state.supervisor.generation = state.supervisor.generation.saturating_add(1);
            state.supervisor.restart_pending = false;
            for slot in state.runs.values() {
                slot.cancel.store(true, Ordering::Release);
            }
            self.supervisor_cv.notify_all();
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
    managed_generation: Option<u64>,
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
            hub.emit_event(WsServerMessage::RunEvent {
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

    let final_summary = finalize_run_outcome(
        &hub,
        &run_id,
        &slot,
        outcome,
        last_stderr_len,
        retain_full_outcome,
    );

    if let Some(generation) = managed_generation {
        handle_managed_run_exit(&hub, &run_id, &slot, &final_summary, generation);
    }
}

fn handle_managed_run_exit(
    hub: &Arc<WorkflowHub>,
    run_id: &str,
    slot: &RunSlot,
    final_summary: &RunSummary,
    generation: u64,
) {
    let run_duration = slot.started.elapsed();
    let cancelled =
        final_summary.state == RunState::Cancelled || slot.cancel.load(Ordering::Acquire);
    let should_restart = !cancelled
        && match hub.restart_policy() {
            RestartPolicy::Never => false,
            RestartPolicy::OnFailure => final_summary.state == RunState::Failed,
            RestartPolicy::Always => {
                matches!(final_summary.state, RunState::Succeeded | RunState::Failed)
            }
        };

    let mut state = hub.state.lock().expect("runs state lock");
    if state.supervisor.active_run_id.as_deref() == Some(run_id) {
        state.supervisor.active_run_id = None;
    }
    hub.supervisor_cv.notify_all();

    if !should_restart || state.closed || state.supervisor.generation != generation {
        return;
    }
    if run_duration >= hub.config.restart_backoff_reset_after {
        state.supervisor.consecutive_restarts = 0;
    }

    loop {
        if state.closed || state.supervisor.generation != generation {
            state.supervisor.restart_pending = false;
            return;
        }
        let attempt = state.supervisor.consecutive_restarts;
        let delay = compute_restart_backoff(
            hub.config.restart_initial_backoff,
            hub.config.restart_max_backoff,
            attempt,
        );
        state.supervisor.consecutive_restarts = attempt.saturating_add(1);
        state.supervisor.restart_pending = true;
        let deadline = Instant::now() + delay;
        loop {
            if state.closed || state.supervisor.generation != generation {
                state.supervisor.restart_pending = false;
                return;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (guard, timeout_res) = hub
                .supervisor_cv
                .wait_timeout(state, remaining)
                .expect("runs state lock");
            state = guard;
            if timeout_res.timed_out() {
                break;
            }
        }
        if state.closed || state.supervisor.generation != generation {
            state.supervisor.restart_pending = false;
            return;
        }
        drop(state);

        match hub.start_run_inner(StartRunRequest::default(), false, Some(generation)) {
            Ok(_) | Err(WorkflowHubError::Closed) => return,
            Err(err) => {
                eprintln!(
                    "warning: failed to restart autostart workflow `{}`: {err}",
                    hub.config.flow_name.as_deref().unwrap_or_else(|| {
                        hub.config
                            .executable
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("workflow")
                    })
                );
                state = hub.state.lock().expect("runs state lock");
            }
        }
    }
}

fn compute_restart_backoff(initial: Duration, max: Duration, attempt: u32) -> Duration {
    let base = initial.min(max);
    if base.is_zero() {
        return Duration::ZERO;
    }
    let factor = 1u32.checked_shl(attempt.min(30)).unwrap_or(u32::MAX);
    base.saturating_mul(factor).min(max)
}

fn finalize_run_outcome(
    hub: &WorkflowHub,
    run_id: &str,
    slot: &RunSlot,
    outcome: Result<LocalOutcome, RunError>,
    last_stderr_len: usize,
    retain_full_outcome: bool,
) -> RunSummary {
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
                hub.emit_event(WsServerMessage::RunEvent {
                    event: RunEvent::Output {
                        run_id: run_id.to_owned(),
                        stream: ObservationStream::Stderr,
                        text: delta,
                    },
                });
            }
            let stdout_text = String::from_utf8_lossy(&outcome.stdout).into_owned();
            let stderr_text = outcome.stderr.clone();
            if !stdout_text.is_empty() {
                slot.observation
                    .push_output(ObservationStream::Stdout, stdout_text.clone());
            }
            let capture_error = outcome.capture_error.clone();
            {
                let mut out = slot.output.lock().expect("run output lock");
                out.stdout = stdout_text;
                out.stderr = stderr_text;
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

    if let Some(store) = &hub.config.observation_store {
        let (stdout, stderr) = {
            let out = slot.output.lock().expect("run output lock");
            (out.stdout.clone(), out.stderr.clone())
        };
        let _ = store.record_run_finished(&FinishedObservationRun {
            run_id: run_id.to_owned(),
            state: final_summary.state,
            finished_at_ms: finished_at,
            exit_code: final_summary.exit_code,
            signal: final_summary.signal,
            stdout,
            stderr,
            error: final_summary.error.clone(),
            capture_error: final_summary.capture_error.clone(),
        });
    }

    hub.emit_event(WsServerMessage::RunEvent {
        event: RunEvent::Finished {
            run: final_summary.clone(),
        },
    });
    final_summary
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use mf_runtime::{CompiledGraph, WorkflowManifest};
    use std::process::ExitStatus;

    fn sample_manifest() -> WorkflowManifest {
        WorkflowManifest::from_graph(
            &CompiledGraph {
                definition: serde_json::from_value(serde_json::json!({
                    "version": "2026-10-03",
                    "dependencies": {},
                    "nodes": []
                }))
                .unwrap(),
                execution_order: vec![],
                relations: Default::default(),
                children: Default::default(),
            },
            WorkflowInputSchema::default(),
        )
        .unwrap()
    }

    fn elf_with_manifest(manifest: &WorkflowManifest) -> Vec<u8> {
        let payload = manifest.to_bytes().unwrap();
        let names = b"\0.shstrtab\0.mf_manifest\0";
        let count = 3usize;
        let table_end = 64 + count * 64;
        let payload_offset = table_end + names.len();
        let mut bytes = vec![0u8; payload_offset + payload.len()];
        let put16 = |buf: &mut [u8], off: usize, v: u16| {
            buf[off..off + 2].copy_from_slice(&v.to_le_bytes())
        };
        let put32 = |buf: &mut [u8], off: usize, v: u32| {
            buf[off..off + 4].copy_from_slice(&v.to_le_bytes())
        };
        let put64 = |buf: &mut [u8], off: usize, v: u64| {
            buf[off..off + 8].copy_from_slice(&v.to_le_bytes())
        };
        bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        put16(&mut bytes, 16, 2);
        put16(&mut bytes, 18, 62);
        put32(&mut bytes, 20, 1);
        put64(&mut bytes, 40, 64);
        put16(&mut bytes, 52, 64);
        put16(&mut bytes, 54, 56);
        put16(&mut bytes, 58, 64);
        put16(&mut bytes, 60, count as u16);
        put16(&mut bytes, 62, 1);
        put32(&mut bytes, 128, 1);
        put32(&mut bytes, 132, 3);
        put64(&mut bytes, 152, table_end as u64);
        put64(&mut bytes, 160, names.len() as u64);
        put32(&mut bytes, 192, 11);
        put32(&mut bytes, 196, 1);
        put64(&mut bytes, 216, payload_offset as u64);
        put64(&mut bytes, 224, payload.len() as u64);
        bytes[table_end..payload_offset].copy_from_slice(names);
        bytes[payload_offset..].copy_from_slice(&payload);
        bytes
    }

    fn open_test_hub(
        dir: &Path,
        max_concurrent_runs: usize,
        max_retained_runs: usize,
    ) -> Arc<WorkflowHub> {
        let exe = dir.join("workflow-bin");
        std::fs::write(&exe, elf_with_manifest(&sample_manifest())).unwrap();
        let mut config = WorkflowHubConfig::new(exe, RunOptions::default());
        config.max_concurrent_runs = max_concurrent_runs;
        config.max_retained_runs = max_retained_runs;
        WorkflowHub::open(config).unwrap()
    }

    fn make_slot(run_id: &str, state: RunState) -> Arc<RunSlot> {
        let observation = ObservationBuffer::new(
            ObservationTarget::Run {
                run_id: run_id.to_owned(),
            },
            run_id.to_owned(),
            "wf-test".into(),
            serde_json::json!({}),
            DEFAULT_MAX_OBSERVATION_BYTES,
        );
        Arc::new(RunSlot {
            summary: Mutex::new(RunSummary {
                run_id: run_id.to_owned(),
                flow: None,
                workflow_id: "wf-test".into(),
                state,
                created_at_ms: unix_ms(),
                finished_at_ms: state.is_terminal().then(unix_ms),
                elapsed_ms: 0,
                exit_code: None,
                signal: None,
                inputs: vec![],
                error: None,
                capture_error: None,
            }),
            output: Mutex::new(RunOutputData {
                stdout: "out".into(),
                stderr: "err".into(),
                capture_error: None,
                full_outcome: None,
            }),
            observation,
            cancel: Arc::new(AtomicBool::new(false)),
            started: Instant::now(),
        })
    }

    #[test]
    fn workflow_hub_error_to_reply_maps_all_variants() {
        let cases: Vec<(WorkflowHubError, StatusCode, ErrorCode)> = vec![
            (
                RunNotFoundSnafu {
                    run_id: "r1".to_owned(),
                }
                .build(),
                StatusCode::NOT_FOUND,
                ErrorCode::NotFound,
            ),
            (
                CapacitySnafu { limit: 4usize }.build(),
                StatusCode::TOO_MANY_REQUESTS,
                ErrorCode::CapacityExceeded,
            ),
            (
                WorkflowHubError::Closed,
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorCode::Closed,
            ),
            (
                WorkflowHubError::StdinUnsupported,
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
            ),
            (
                mf_runtime::WorkflowInputTooLargeSnafu { limit: 16usize }
                    .build()
                    .into(),
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
            ),
            (
                WorkflowHubError::InputFile {
                    source: std::io::Error::other("disk"),
                },
                StatusCode::INTERNAL_SERVER_ERROR,
                ErrorCode::Internal,
            ),
            (
                WorkflowHubError::Json {
                    source: serde_json::from_str::<serde_json::Value>("{").unwrap_err(),
                },
                StatusCode::INTERNAL_SERVER_ERROR,
                ErrorCode::Internal,
            ),
        ];

        for (error, expected_status, expected_code) in cases {
            let (status, reply) = error.to_reply();
            assert_eq!(status, expected_status);
            assert_eq!(reply.code, expected_code);
            assert!(!reply.message.is_empty());
        }
    }

    #[test]
    fn get_run_output_observation_and_cancel_handle_missing_and_present_runs() {
        let dir = tempfile::tempdir().unwrap();
        let hub = open_test_hub(dir.path(), 4, 8);

        assert!(matches!(
            hub.get_run("missing"),
            Err(WorkflowHubError::RunNotFound { .. })
        ));
        assert!(matches!(
            hub.get_run_output("missing"),
            Err(WorkflowHubError::RunNotFound { .. })
        ));
        assert!(hub.observation_info("missing").is_none());
        assert!(matches!(
            hub.cancel_run("missing"),
            Err(WorkflowHubError::RunNotFound { .. })
        ));
        assert!(hub.take_full_outcome("missing").is_none());

        let slot = make_slot("run-1", RunState::Running);
        {
            let mut state = hub.state.lock().unwrap();
            state.runs.insert("run-1".into(), Arc::clone(&slot));
            state.order.push_back("run-1".into());
        }

        let summary = hub.get_run("run-1").unwrap();
        assert_eq!(summary.run_id, "run-1");
        assert_eq!(summary.state, RunState::Running);

        let output = hub.get_run_output("run-1").unwrap();
        assert_eq!(output.run_id, "run-1");
        assert_eq!(output.stdout, "out");
        assert_eq!(output.stderr, "err");

        let obs_info = hub.observation_info("run-1").unwrap();
        assert_eq!(obs_info.run_id, "run-1");

        let cancelled = hub.cancel_run("run-1").unwrap();
        assert_eq!(cancelled.run_id, "run-1");
        assert!(slot.cancel.load(Ordering::Acquire));

        let listed = hub.list_runs();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].run_id, "run-1");
    }

    #[test]
    fn start_run_enforces_capacity_reaps_finished_workers_and_rejects_closed() {
        let dir = tempfile::tempdir().unwrap();
        let hub = open_test_hub(dir.path(), 1, 8);

        let finished_worker = thread::spawn(|| {});
        while !finished_worker.is_finished() {
            thread::sleep(Duration::from_millis(1));
        }
        let active_slot = make_slot("active-1", RunState::Running);
        {
            let mut state = hub.state.lock().unwrap();
            state.runs.insert("active-1".into(), active_slot);
            state.order.push_back("active-1".into());
            state.workers.push(finished_worker);
        }

        let err = hub
            .start_run(StartRunRequest::default(), false)
            .unwrap_err();
        assert!(matches!(err, WorkflowHubError::Capacity { limit: 1 }));
        assert!(hub.state.lock().unwrap().workers.is_empty());

        hub.shutdown();
        // Second shutdown is a no-op.
        hub.shutdown();
        let closed_err = hub
            .start_run(StartRunRequest::default(), false)
            .unwrap_err();
        assert!(matches!(closed_err, WorkflowHubError::Closed));
    }

    #[test]
    fn finalize_run_outcome_handles_tail_stderr_cancel_failure_and_error() {
        let dir = tempfile::tempdir().unwrap();
        let hub = open_test_hub(dir.path(), 4, 8);
        let mut rx = hub.subscribe_events();

        // Success with trailing stderr delta, stdout, and retained outcome.
        let slot_ok = make_slot("run-ok", RunState::Running);
        {
            let mut state = hub.state.lock().unwrap();
            state.runs.insert("run-ok".into(), Arc::clone(&slot_ok));
            state.order.push_back("run-ok".into());
        }
        finalize_run_outcome(
            &hub,
            "run-ok",
            &slot_ok,
            Ok(LocalOutcome {
                status: ExitStatus::from_raw(0),
                interrupted: false,
                stdout: b"hello stdout\n".to_vec(),
                stderr: "prefix-tail".into(),
                capture_error: None,
                capture_failure: None,
                call_events: mf_chat::CallEventCollector::default(),
            }),
            7,
            true,
        );
        match rx.try_recv().unwrap() {
            WsServerMessage::RunEvent {
                event:
                    RunEvent::Output {
                        run_id,
                        stream,
                        text,
                    },
            } => {
                assert_eq!(run_id, "run-ok");
                assert_eq!(stream, ObservationStream::Stderr);
                assert_eq!(text, "tail");
            }
            other => panic!("unexpected event: {other:?}"),
        }
        match rx.try_recv().unwrap() {
            WsServerMessage::RunEvent {
                event: RunEvent::Finished { run },
            } => {
                assert_eq!(run.run_id, "run-ok");
                assert_eq!(run.state, RunState::Succeeded);
                assert_eq!(run.exit_code, Some(0));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(hub.take_full_outcome("run-ok").is_some());
        assert!(hub.take_full_outcome("run-ok").is_none());

        // Interrupted run becomes Cancelled.
        let slot_cancel = make_slot("run-cancel", RunState::Running);
        finalize_run_outcome(
            &hub,
            "run-cancel",
            &slot_cancel,
            Ok(LocalOutcome {
                status: ExitStatus::from_raw(2),
                interrupted: true,
                stdout: Vec::new(),
                stderr: String::new(),
                capture_error: None,
                capture_failure: None,
                call_events: mf_chat::CallEventCollector::default(),
            }),
            0,
            false,
        );
        assert_eq!(
            slot_cancel.summary.lock().unwrap().state,
            RunState::Cancelled
        );

        // Non-zero exit becomes Failed.
        let slot_fail = make_slot("run-fail", RunState::Running);
        finalize_run_outcome(
            &hub,
            "run-fail",
            &slot_fail,
            Ok(LocalOutcome {
                status: ExitStatus::from_raw(1 << 8),
                interrupted: false,
                stdout: Vec::new(),
                stderr: String::new(),
                capture_error: None,
                capture_failure: None,
                call_events: mf_chat::CallEventCollector::default(),
            }),
            0,
            false,
        );
        assert_eq!(slot_fail.summary.lock().unwrap().state, RunState::Failed);

        // Polling error sets error message and Failed state.
        let slot_err = make_slot("run-err", RunState::Running);
        finalize_run_outcome(
            &hub,
            "run-err",
            &slot_err,
            Err(RunError::TerminalRequired),
            0,
            false,
        );
        let err_summary = slot_err.summary.lock().unwrap().clone();
        assert_eq!(err_summary.state, RunState::Failed);
        assert!(err_summary.error.is_some());
        assert!(slot_err.observation.info().finished_at_ms.is_some());
    }

    #[test]
    fn evict_retained_runs_evicts_oldest_terminal_and_preserves_running() {
        let mut state = RunsState {
            closed: false,
            runs: BTreeMap::new(),
            order: VecDeque::new(),
            workers: Vec::new(),
            supervisor: SupervisorState::default(),
        };
        for (id, run_state) in [
            ("running-1", RunState::Running),
            ("done-1", RunState::Succeeded),
            ("done-2", RunState::Failed),
        ] {
            state.runs.insert(id.into(), make_slot(id, run_state));
            state.order.push_back(id.into());
        }

        evict_retained_runs(&mut state, 1);
        assert_eq!(state.order.len(), 1);
        assert!(state.runs.contains_key("running-1"));
        assert!(!state.runs.contains_key("done-1"));
        assert!(!state.runs.contains_key("done-2"));

        // When all runs are non-terminal, eviction stops without dropping active runs.
        state.runs.insert(
            "running-2".into(),
            make_slot("running-2", RunState::Running),
        );
        state.order.push_back("running-2".into());
        evict_retained_runs(&mut state, 1);
        assert_eq!(state.order.len(), 2);
        assert!(state.runs.contains_key("running-1"));
        assert!(state.runs.contains_key("running-2"));
    }

    #[test]
    fn write_argument_file_handles_empty_valid_and_oversized_arguments() {
        assert!(
            write_argument_file(&WorkflowArguments::default())
                .unwrap()
                .is_none()
        );

        let small = WorkflowArguments::try_from(serde_json::json!({"node.port": "ok"})).unwrap();
        let file = write_argument_file(&small).unwrap().unwrap();
        let written = std::fs::read_to_string(file.path()).unwrap();
        assert!(written.contains("node.port"));

        let oversized = WorkflowArguments::try_from(serde_json::json!({
            "node.port": "a".repeat(MAX_WORKFLOW_INPUT_BYTES + 64)
        }))
        .unwrap();
        let err = write_argument_file(&oversized).unwrap_err();
        assert!(matches!(
            err,
            WorkflowHubError::Inputs {
                source: mf_runtime::WorkflowInputError::TooLarge { .. }
            }
        ));
    }

    #[test]
    fn reload_updates_loaded_workflow_and_fails_when_binary_missing() {
        let dir = tempfile::tempdir().unwrap();
        let hub = open_test_hub(dir.path(), 4, 8);
        let mut rx = hub.subscribe_events();

        let reply = hub.reload().unwrap();
        assert_eq!(reply.disposition, ReloadDisposition::Completed);
        assert!(reply.server.is_some());
        assert!(matches!(
            rx.try_recv().unwrap(),
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::WorkflowReloaded { .. }
            }
        ));

        std::fs::remove_file(dir.path().join("workflow-bin")).unwrap();
        assert!(matches!(hub.reload(), Err(WorkflowHubError::Runner { .. })));
    }

    #[test]
    fn observation_store_persists_finalized_runs_and_serves_history_after_memory_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let store = ObservationStore::open(&dir.path().join("observations.sqlite"), 10).unwrap();
        let exe = dir.path().join("workflow-bin");
        std::fs::write(&exe, elf_with_manifest(&sample_manifest())).unwrap();

        let mut config = WorkflowHubConfig::new(exe.clone(), RunOptions::default());
        config.flow_name = Some("alpha".into());
        config.observation_store = Some(Arc::clone(&store));
        let hub = WorkflowHub::open(config).unwrap();
        assert!(hub.observation_store().is_some());

        store
            .record_run_started(&StartedObservationRun {
                run_id: "persisted-run".into(),
                target: ObservationTarget::Run {
                    run_id: "persisted-run".into(),
                },
                flow: Some("alpha".into()),
                workflow_id: "wf-test".into(),
                description: serde_json::json!({ "workflow_id": "wf-test" }),
                started_at_ms: 100,
                inputs: vec![],
            })
            .unwrap();
        let slot = make_slot("persisted-run", RunState::Running);
        slot.observation
            .push_frame(mf_protocol::ObservationFrameKind::Logs, b"raw-otlp");
        store
            .record_frame(&mf_protocol::BinaryObservationFrame {
                kind: mf_protocol::ObservationFrameKind::Logs,
                target: ObservationTarget::Run {
                    run_id: "persisted-run".into(),
                },
                run_id: "persisted-run".into(),
                obs_seq: 1,
                payload: b"raw-otlp".to_vec(),
            })
            .unwrap();
        let outcome = LocalOutcome {
            status: ExitStatus::from_raw(0),
            stdout: b"persisted-stdout".to_vec(),
            stderr: "persisted-stderr".into(),
            capture_error: None,
            capture_failure: None,
            call_events: mf_chat::CallEventCollector::default(),
            interrupted: false,
        };
        finalize_run_outcome(&hub, "persisted-run", &slot, Ok(outcome), 0, false);

        // Fresh hub pointing at the same SQLite store has an empty in-memory map,
        // so list_runs/get_run/get_run_output/observation_buffer all fall back to SQLite.
        let mut fresh_cfg = WorkflowHubConfig::new(exe, RunOptions::default());
        fresh_cfg.flow_name = Some("alpha".into());
        fresh_cfg.observation_store = Some(store);
        let fresh = WorkflowHub::open(fresh_cfg).unwrap();

        let listed = fresh.list_runs();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].run_id, "persisted-run");
        assert_eq!(
            fresh.get_run("persisted-run").unwrap().state,
            RunState::Succeeded
        );
        let out = fresh.get_run_output("persisted-run").unwrap();
        assert_eq!(out.stdout, "persisted-stdout");
        assert_eq!(out.stderr, "persisted-stderr");
        let replay = fresh
            .observation_buffer("persisted-run")
            .unwrap()
            .replay_and_subscribe(None)
            .0;
        assert_eq!(replay.frames.len(), 1);
        assert_eq!(replay.frames[0].payload, b"raw-otlp");
        assert!(matches!(
            fresh.get_run("absent"),
            Err(WorkflowHubError::RunNotFound { .. })
        ));
        assert!(matches!(
            fresh.get_run_output("absent"),
            Err(WorkflowHubError::RunNotFound { .. })
        ));
    }

    #[test]
    fn compute_restart_backoff_doubles_clamps_and_handles_zero_and_large_attempts() {
        let initial = Duration::from_secs(1);
        let max = Duration::from_secs(10);
        assert_eq!(
            compute_restart_backoff(initial, max, 0),
            Duration::from_secs(1)
        );
        assert_eq!(
            compute_restart_backoff(initial, max, 1),
            Duration::from_secs(2)
        );
        assert_eq!(
            compute_restart_backoff(initial, max, 2),
            Duration::from_secs(4)
        );
        assert_eq!(
            compute_restart_backoff(initial, max, 3),
            Duration::from_secs(8)
        );
        assert_eq!(
            compute_restart_backoff(initial, max, 4),
            Duration::from_secs(10)
        );
        assert_eq!(
            compute_restart_backoff(initial, max, u32::MAX),
            Duration::from_secs(10)
        );
        assert_eq!(
            compute_restart_backoff(Duration::ZERO, max, 5),
            Duration::ZERO
        );
        assert_eq!(
            compute_restart_backoff(Duration::from_secs(20), max, 0),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn autostart_open_validates_required_defaults_and_reports_policy_in_server_info() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("required-bin");
        let manifest = WorkflowManifest::from_graph(
            &CompiledGraph {
                definition: serde_json::from_value(serde_json::json!({
                    "version": "2026-10-03",
                    "dependencies": {},
                    "nodes": [{"id": "params", "kind": "test.params"}]
                }))
                .unwrap(),
                execution_order: vec!["params".into()],
                relations: Default::default(),
                children: Default::default(),
            },
            serde_json::from_value(serde_json::json!({
                "inputs": {
                    "params": {
                        "topic": { "type": "string", "required": true }
                    }
                },
                "stdin": {}
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(&exe, elf_with_manifest(&manifest)).unwrap();

        // Autostart fails fast when required inputs have no startup default.
        let mut missing_cfg = WorkflowHubConfig::new(exe.clone(), RunOptions::default());
        missing_cfg.autostart = true;
        missing_cfg.restart_policy = RestartPolicy::OnFailure;
        assert!(matches!(
            WorkflowHub::open(missing_cfg),
            Err(WorkflowHubError::Inputs { .. })
        ));

        // Non-autostart opens fine without required defaults and always reports Never policy.
        let mut standby_cfg = WorkflowHubConfig::new(exe.clone(), RunOptions::default());
        standby_cfg.restart_policy = RestartPolicy::Always;
        let standby = WorkflowHub::open(standby_cfg).unwrap();
        assert!(!standby.autostart());
        assert_eq!(standby.restart_policy(), RestartPolicy::Never);
        let standby_info = standby.server_info().workflow.unwrap();
        assert!(!standby_info.autostart);
        assert_eq!(standby_info.restart_policy, RestartPolicy::Never);
        assert!(standby.start_autostart().unwrap().is_none());

        // Autostart with required default succeeds and exposes policy in ServerInfo.
        let mut ok_cfg = WorkflowHubConfig::new(
            exe,
            RunOptions {
                inputs: Some(r#"{"params.topic":"events"}"#.into()),
                ..Default::default()
            },
        );
        ok_cfg.autostart = true;
        ok_cfg.restart_policy = RestartPolicy::Always;
        let hub = WorkflowHub::open(ok_cfg).unwrap();
        assert!(hub.autostart());
        assert_eq!(hub.restart_policy(), RestartPolicy::Always);
        let info = hub.server_info().workflow.unwrap();
        assert!(info.autostart);
        assert_eq!(info.restart_policy, RestartPolicy::Always);
    }

    #[test]
    fn autostart_supervisor_handles_idempotency_backoff_reset_capacity_retry_and_early_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("supervisor-bin");
        std::fs::write(&exe, elf_with_manifest(&sample_manifest())).unwrap();

        let mut cfg = WorkflowHubConfig::new(exe, RunOptions::default());
        cfg.max_concurrent_runs = 1;
        cfg.autostart = true;
        cfg.restart_policy = RestartPolicy::OnFailure;
        cfg.restart_initial_backoff = Duration::from_secs(30);
        cfg.restart_max_backoff = Duration::from_secs(60);
        cfg.restart_backoff_reset_after = Duration::ZERO;
        let hub = WorkflowHub::open(cfg).unwrap();

        // Simulate an already-active managed run: start_autostart() must be a no-op.
        let slot = make_slot("managed-1", RunState::Running);
        {
            let mut state = hub.state.lock().unwrap();
            state.runs.insert("managed-1".into(), Arc::clone(&slot));
            state.order.push_back("managed-1".into());
            state.supervisor.generation = 1;
            state.supervisor.active_run_id = Some("managed-1".into());
            state.supervisor.consecutive_restarts = 3;
        }
        assert!(hub.start_autostart().unwrap().is_none());

        // Trigger handle_managed_run_exit on a failed run with a long 30s backoff:
        // backoff resets because restart_backoff_reset_after == 0, then shutdown wakes it immediately.
        let mut failed_summary = slot.summary_snapshot();
        failed_summary.state = RunState::Failed;
        let hub_bg = Arc::clone(&hub);
        let slot_bg = Arc::clone(&slot);
        let waiter = thread::spawn(move || {
            handle_managed_run_exit(&hub_bg, "managed-1", &slot_bg, &failed_summary, 1);
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if hub.state.lock().unwrap().supervisor.restart_pending {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(hub.state.lock().unwrap().supervisor.restart_pending);
        // Consecutive restarts was reset from 3 -> 0 before incrementing to 1 for the pending wait.
        assert_eq!(hub.state.lock().unwrap().supervisor.consecutive_restarts, 1);

        // Shutdown interrupts the 30s backoff sleep immediately.
        let started_shutdown = Instant::now();
        hub.shutdown();
        waiter.join().unwrap();
        assert!(
            started_shutdown.elapsed() < Duration::from_secs(2),
            "shutdown must wake backoff sleep immediately"
        );
    }

    #[test]
    fn autostart_backoff_retries_when_restart_attempt_fails_transiently() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("retry-bin");
        std::fs::write(&exe, elf_with_manifest(&sample_manifest())).unwrap();

        let mut cfg = WorkflowHubConfig::new(exe, RunOptions::default());
        cfg.max_concurrent_runs = 1;
        cfg.autostart = true;
        cfg.restart_policy = RestartPolicy::OnFailure;
        cfg.restart_initial_backoff = Duration::from_millis(10);
        cfg.restart_max_backoff = Duration::from_millis(20);
        let hub = WorkflowHub::open(cfg).unwrap();

        // Fill capacity with an unrelated active run so restart attempts fail with Capacity and retry.
        let blocker = make_slot("blocker", RunState::Running);
        let managed = make_slot("managed-fail", RunState::Running);
        {
            let mut state = hub.state.lock().unwrap();
            state.runs.insert("blocker".into(), blocker);
            state.order.push_back("blocker".into());
            state
                .runs
                .insert("managed-fail".into(), Arc::clone(&managed));
            state.order.push_back("managed-fail".into());
            state.supervisor.generation = 1;
            state.supervisor.active_run_id = Some("managed-fail".into());
        }
        let mut failed_summary = managed.summary_snapshot();
        failed_summary.state = RunState::Failed;
        let hub_bg = Arc::clone(&hub);
        let managed_bg = Arc::clone(&managed);
        let waiter = thread::spawn(move || {
            handle_managed_run_exit(&hub_bg, "managed-fail", &managed_bg, &failed_summary, 1);
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if hub.state.lock().unwrap().supervisor.consecutive_restarts >= 2 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            hub.state.lock().unwrap().supervisor.consecutive_restarts >= 2,
            "failed restart attempt should back off and retry"
        );
        hub.shutdown();
        waiter.join().unwrap();
    }
}
