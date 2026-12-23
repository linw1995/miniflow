//! Unified multi-flow registry and coordinator hosting mixed workflow and chat flows.

use crate::server::{
    actor_hub::ActorHub,
    chat_hub::{ChatHub, ChatHubConfig, ChatHubError},
    observation::{DEFAULT_MAX_OBSERVATION_BYTES, ObservationBuffer, unix_ms},
    observation_store::{
        DEFAULT_MAX_RETAINED_STORE_RUNS, LogQuery, ObservationStore, ObservationStoreError,
        SpanQuery,
    },
    schedule_expr::ScheduleExprError,
    scheduler::ScheduleHub,
    workflow_hub::{
        DEFAULT_RESTART_BACKOFF_RESET_AFTER, DEFAULT_RESTART_INITIAL_BACKOFF,
        DEFAULT_RESTART_MAX_BACKOFF, WorkflowHub, WorkflowHubConfig, WorkflowHubError,
    },
};
use axum::http::StatusCode;
use fs2::FileExt;
use mf_compiler::{
    ActorCompileOptions, CompileMode as CompilerMode, CompileRequest, PipelineError, RunnerOptions,
    SupportPackages, compile_project_with_mode,
};
use mf_protocol::{
    ErrorCode, ErrorReply, GlobalEvent, PROTOCOL_VERSION, ReloadReply, ServerInfo, ServerMode,
    WsServerMessage,
    flows::{
        CompileFlowRequest, CompileMode as ProtocolCompileMode, FlowInfo, FlowKind,
        FlowReloadReply, RegisterFlowRequest, UnregisterFlowReply,
    },
    schedules::{
        CreateScheduleRequest, DeleteScheduleReply, ScheduleInfo, ScheduleListReply,
        UpdateScheduleRequest,
    },
    workflow::{
        RestartPolicy, RunLogsReply, RunOutputReply, RunSpansReply, RunSummary, StartRunRequest,
    },
};
use mf_tui::{chat::ChatOptions, run::RunOptions};
use serde::{Deserialize, Serialize};
use snafu::{IntoError, ResultExt, Snafu, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use tempfile::{NamedTempFile, TempDir};
use tokio::sync::broadcast;

const PERSISTENCE_VERSION: u32 = 1;
const DEFAULT_MAX_CONCURRENT_RUNS: usize = 4;
const DEFAULT_MAX_ACTIVE_SESSIONS: usize = 4;

fn protocol_to_compiler_mode(mode: ProtocolCompileMode) -> CompilerMode {
    match mode {
        ProtocolCompileMode::Static => CompilerMode::Static,
        ProtocolCompileMode::Actor => CompilerMode::Actor,
    }
}

fn compiler_to_protocol_mode(mode: CompilerMode) -> ProtocolCompileMode {
    match mode {
        CompilerMode::Static => ProtocolCompileMode::Static,
        CompilerMode::Actor => ProtocolCompileMode::Actor,
    }
}

#[derive(Debug, Snafu)]
#[snafu(visibility(pub(crate)))]
pub enum MultiFlowHubError {
    #[snafu(transparent)]
    Workflow {
        #[snafu(source(from(WorkflowHubError, Box::new)))]
        source: Box<WorkflowHubError>,
    },
    #[snafu(transparent)]
    Chat {
        #[snafu(source(from(ChatHubError, Box::new)))]
        source: Box<ChatHubError>,
    },
    #[snafu(transparent)]
    ObservationStore { source: ObservationStoreError },
    #[snafu(display("could not compile flow `{name}`: {source}"))]
    Compile {
        name: String,
        #[snafu(source(from(PipelineError, Box::new)))]
        source: Box<PipelineError>,
    },
    #[snafu(display("invalid flow name `{name}`: {reason}"))]
    InvalidName { name: String, reason: &'static str },
    #[snafu(display("{reason}"))]
    InvalidRequest { reason: String },
    #[snafu(display("dynamic flow registration is only enabled in multi-flow server mode"))]
    DynamicFlowsDisabled,
    #[snafu(display("flow `{name}` not found"))]
    FlowNotFound { name: String },
    #[snafu(display("flow `{name}` is already registered; set replace=true to overwrite"))]
    FlowAlreadyExists { name: String },
    #[snafu(display("flow `{name}` is currently being compiled or updated"))]
    FlowInProgress { name: String },
    #[snafu(display("flow `{name}` is a {actual:?} flow, expected {expected:?}"))]
    FlowKindMismatch {
        name: String,
        expected: FlowKind,
        actual: FlowKind,
    },
    #[snafu(display("run `{run_id}` not found"))]
    RunNotFound { run_id: String },
    #[snafu(display("session `{session_id}` not found"))]
    SessionNotFound { session_id: String },
    #[snafu(display("schedule `{schedule_id}` not found"))]
    ScheduleNotFound { schedule_id: String },
    #[snafu(display("invalid schedule expression: {source}"))]
    ScheduleExpr { source: ScheduleExprError },
    #[snafu(display("could not lock server state directory at {path:?}: {source}"))]
    StateLock { path: PathBuf, source: io::Error },
    #[snafu(display("could not access server state file {path:?}: {source}"))]
    PersistenceIo { path: PathBuf, source: io::Error },
    #[snafu(display("could not encode or decode server state file {path:?}: {source}"))]
    PersistenceJson {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[snafu(display("server is closed"))]
    Closed,
}

impl MultiFlowHubError {
    pub fn to_reply(&self) -> (StatusCode, ErrorReply) {
        match self {
            Self::Workflow { source } => source.to_reply(),
            Self::Chat { source } => source.to_reply(),
            Self::InvalidName { .. }
            | Self::InvalidRequest { .. }
            | Self::DynamicFlowsDisabled
            | Self::FlowKindMismatch { .. }
            | Self::ScheduleExpr { .. } => (
                StatusCode::BAD_REQUEST,
                ErrorReply {
                    code: ErrorCode::BadRequest,
                    message: self.to_string(),
                },
            ),
            Self::FlowNotFound { .. }
            | Self::RunNotFound { .. }
            | Self::SessionNotFound { .. }
            | Self::ScheduleNotFound { .. } => (
                StatusCode::NOT_FOUND,
                ErrorReply {
                    code: ErrorCode::NotFound,
                    message: self.to_string(),
                },
            ),
            Self::FlowAlreadyExists { .. } | Self::StateLock { .. } => (
                StatusCode::CONFLICT,
                ErrorReply {
                    code: ErrorCode::Conflict,
                    message: self.to_string(),
                },
            ),
            Self::FlowInProgress { .. } => (
                StatusCode::CONFLICT,
                ErrorReply {
                    code: ErrorCode::Busy,
                    message: self.to_string(),
                },
            ),
            Self::Closed => (
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorReply {
                    code: ErrorCode::Closed,
                    message: self.to_string(),
                },
            ),
            Self::Compile { .. } => (
                StatusCode::BAD_REQUEST,
                ErrorReply {
                    code: ErrorCode::BadRequest,
                    message: self.to_string(),
                },
            ),
            Self::PersistenceIo { .. }
            | Self::PersistenceJson { .. }
            | Self::ObservationStore { .. } => (
                StatusCode::INTERNAL_SERVER_ERROR,
                ErrorReply {
                    code: ErrorCode::Internal,
                    message: self.to_string(),
                },
            ),
        }
    }
}

/// Initial flow specification supplied at server startup (e.g. via `mf serve --flow`).
#[derive(Clone, Debug)]
pub struct InitialFlowSpec {
    pub name: String,
    pub kind: FlowKind,
    pub executable: PathBuf,
    pub run_options: RunOptions,
    pub chat_db: Option<PathBuf>,
    pub chat_profile: Option<String>,
    pub max_concurrent_runs: Option<usize>,
    pub max_active_sessions: Option<usize>,
    pub autostart: bool,
    pub restart_policy: RestartPolicy,
}

/// Configuration for a multi-flow server (`mf serve`).
#[derive(Clone, Debug)]
pub struct MultiFlowHubConfig {
    /// Directory for persisted `flows.json`, compiled artifacts, build caches, and per-flow chat DBs.
    /// `None` runs in ephemeral in-memory mode (backed by a private temporary directory).
    pub state_dir: Option<PathBuf>,
    /// Initial flows registered on startup (overriding persisted entries of the same name).
    pub initial_flows: Vec<InitialFlowSpec>,
    pub default_max_concurrent_runs: usize,
    pub default_max_active_sessions: usize,
    pub max_observation_bytes: usize,
    pub max_retained_observation_runs: usize,
    pub restart_initial_backoff: Duration,
    pub restart_max_backoff: Duration,
    pub restart_backoff_reset_after: Duration,
    pub support_packages: SupportPackages,
    /// Default distribution mode when `CompileFlowRequest.mode` is omitted (`static` by default).
    pub default_compile_mode: CompilerMode,
}

impl Default for MultiFlowHubConfig {
    fn default() -> Self {
        Self {
            state_dir: None,
            initial_flows: Vec::new(),
            default_max_concurrent_runs: DEFAULT_MAX_CONCURRENT_RUNS,
            default_max_active_sessions: DEFAULT_MAX_ACTIVE_SESSIONS,
            max_observation_bytes: DEFAULT_MAX_OBSERVATION_BYTES,
            max_retained_observation_runs: DEFAULT_MAX_RETAINED_STORE_RUNS,
            restart_initial_backoff: DEFAULT_RESTART_INITIAL_BACKOFF,
            restart_max_backoff: DEFAULT_RESTART_MAX_BACKOFF,
            restart_backoff_reset_after: DEFAULT_RESTART_BACKOFF_RESET_AFTER,
            support_packages: crate::support_packages(),
            default_compile_mode: CompilerMode::Static,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedRegistry {
    version: u32,
    flows: Vec<PersistedFlow>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedFlow {
    name: String,
    kind: FlowKind,
    executable: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    definition: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    build_dir: Option<PathBuf>,
    #[serde(default)]
    locked: bool,
    #[serde(default = "default_telemetry")]
    telemetry: bool,
    #[serde(default)]
    compile_mode: ProtocolCompileMode,
    #[serde(default)]
    bundle_actors: bool,
    #[serde(default)]
    arguments: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inputs: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inputs_file: Option<PathBuf>,
    #[serde(default)]
    verbose: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chat_db: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chat_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_concurrent_runs: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_active_sessions: Option<usize>,
    #[serde(default)]
    autostart: bool,
    #[serde(default)]
    restart_policy: RestartPolicy,
    registered_at_ms: i64,
}

fn default_telemetry() -> bool {
    true
}

impl PersistedFlow {
    fn run_options(&self) -> RunOptions {
        RunOptions {
            verbose: self.verbose,
            inputs: self.inputs.clone(),
            inputs_file: self.inputs_file.clone(),
            arguments: self.arguments.iter().map(OsString::from).collect(),
        }
    }
}

#[derive(Clone)]
pub enum FlowBackend {
    Workflow(Arc<WorkflowHub>),
    Chat(Arc<ChatHub>),
}

impl FlowBackend {
    pub fn kind(&self) -> FlowKind {
        match self {
            Self::Workflow(_) => FlowKind::Workflow,
            Self::Chat(_) => FlowKind::Chat,
        }
    }

    pub fn shutdown(&self) {
        match self {
            Self::Workflow(hub) => hub.shutdown(),
            Self::Chat(hub) => hub.shutdown(),
        }
    }
}

struct RegisteredFlow {
    record: PersistedFlow,
    backend: FlowBackend,
}

impl RegisteredFlow {
    fn info(&self) -> FlowInfo {
        let server_info = match &self.backend {
            FlowBackend::Workflow(hub) => hub.server_info(),
            FlowBackend::Chat(hub) => hub.server_info(),
        };
        FlowInfo {
            name: self.record.name.clone(),
            kind: self.record.kind,
            executable: self.record.executable.display().to_string(),
            definition: self
                .record
                .definition
                .as_ref()
                .map(|p| p.display().to_string()),
            workflow_id: server_info.workflow_id,
            description: server_info.description,
            workflow: server_info.workflow,
            chat: server_info.chat,
            registered_at_ms: self.record.registered_at_ms,
        }
    }
}

struct RegistryState {
    closed: bool,
    flows: BTreeMap<String, RegisteredFlow>,
}

struct StorageBacking {
    persist_dir: Option<PathBuf>,
    ephemeral_dir: Option<TempDir>,
    _lock_file: Option<File>,
}

impl StorageBacking {
    fn work_root(&self) -> Option<&Path> {
        self.persist_dir
            .as_deref()
            .or_else(|| self.ephemeral_dir.as_ref().map(TempDir::path))
    }

    fn flows_file(&self) -> Option<PathBuf> {
        self.persist_dir.as_ref().map(|dir| dir.join("flows.json"))
    }

    fn schedules_file(&self) -> Option<PathBuf> {
        self.persist_dir
            .as_ref()
            .map(|dir| dir.join("schedules.json"))
    }
}

struct InProgressGuard {
    set: Arc<Mutex<BTreeSet<String>>>,
    name: String,
}

impl Drop for InProgressGuard {
    fn drop(&mut self) {
        self.set
            .lock()
            .expect("in-progress lock")
            .remove(&self.name);
    }
}

/// Unified hub hosting 0..N workflow and chat flows, or a single locked flow for `mf run`.
pub struct MultiFlowHub {
    mode: ServerMode,
    allow_dynamic_flows: bool,
    primary_flow: Option<String>,
    default_max_concurrent_runs: usize,
    default_max_active_sessions: usize,
    max_observation_bytes: usize,
    restart_initial_backoff: Duration,
    restart_max_backoff: Duration,
    restart_backoff_reset_after: Duration,
    startup_cli_flows: BTreeSet<String>,
    support_packages: SupportPackages,
    default_compile_mode: CompilerMode,
    actor_hub: Arc<ActorHub>,
    storage: StorageBacking,
    observation_store: Option<Arc<ObservationStore>>,
    schedules: Arc<ScheduleHub>,
    state: RwLock<RegistryState>,
    in_progress: Arc<Mutex<BTreeSet<String>>>,
    global_tx: broadcast::Sender<WsServerMessage>,
    runs_tx: broadcast::Sender<WsServerMessage>,
}

impl MultiFlowHub {
    /// Open a native multi-flow server, restoring persisted flows (if any) and registering CLI flows.
    pub fn open(config: MultiFlowHubConfig) -> Result<Arc<Self>, MultiFlowHubError> {
        let storage = open_storage(config.state_dir.as_deref())?;
        let observation_store = storage
            .work_root()
            .map(|root| {
                ObservationStore::open(
                    &root.join("observations.sqlite"),
                    config.max_retained_observation_runs,
                )
            })
            .transpose()?;
        let schedules = ScheduleHub::open(storage.schedules_file())?;
        let (global_tx, _) = broadcast::channel(256);
        let (runs_tx, _) = broadcast::channel(256);

        let startup_cli_flows: BTreeSet<String> = config
            .initial_flows
            .iter()
            .map(|spec| spec.name.clone())
            .collect();

        let hub = Arc::new(Self {
            mode: ServerMode::MultiFlow,
            allow_dynamic_flows: true,
            primary_flow: None,
            default_max_concurrent_runs: config.default_max_concurrent_runs.max(1),
            default_max_active_sessions: config.default_max_active_sessions.max(1),
            max_observation_bytes: config.max_observation_bytes,
            restart_initial_backoff: config.restart_initial_backoff,
            restart_max_backoff: config.restart_max_backoff,
            restart_backoff_reset_after: config.restart_backoff_reset_after,
            startup_cli_flows,
            support_packages: config.support_packages,
            default_compile_mode: config.default_compile_mode,
            actor_hub: Arc::new(ActorHub::new()),
            storage,
            observation_store,
            schedules,
            state: RwLock::new(RegistryState {
                closed: false,
                flows: BTreeMap::new(),
            }),
            in_progress: Arc::new(Mutex::new(BTreeSet::new())),
            global_tx,
            runs_tx,
        });

        // Restore persisted flows first.
        if let Some(flows_path) = hub.storage.flows_file()
            && flows_path.exists()
        {
            let raw = fs::read_to_string(&flows_path).context(PersistenceIoSnafu {
                path: flows_path.clone(),
            })?;
            let persisted: PersistedRegistry =
                serde_json::from_str(&raw).context(PersistenceJsonSnafu {
                    path: flows_path.clone(),
                })?;
            let mut restored = BTreeMap::new();
            for mut record in persisted.flows {
                if let Err(err) = validate_flow_name(&record.name) {
                    eprintln!("warning: skipping persisted flow with invalid name: {err}");
                    continue;
                }
                let persisted_policy =
                    if record.autostart || record.restart_policy != RestartPolicy::Never {
                        Some(record.restart_policy)
                    } else {
                        None
                    };
                match resolve_autostart_policy(record.kind, record.autostart, persisted_policy) {
                    Ok((autostart, restart_policy)) => {
                        record.autostart = autostart;
                        record.restart_policy = restart_policy;
                    }
                    Err(err) => {
                        eprintln!(
                            "warning: skipping persisted flow `{}` with invalid autostart configuration: {err}",
                            record.name
                        );
                        continue;
                    }
                }
                match hub.open_flow_backend(&record) {
                    Ok(backend) => {
                        restored.insert(record.name.clone(), RegisteredFlow { record, backend });
                    }
                    Err(err) => {
                        eprintln!(
                            "warning: skipping persisted flow `{}` ({:?}): {err}",
                            record.name, record.executable
                        );
                    }
                }
            }
            hub.state.write().expect("registry write lock").flows = restored;
        }

        // Apply startup CLI flows (replacing persisted entries with matching names).
        let mut changed = false;
        for spec in config.initial_flows {
            validate_flow_name(&spec.name)?;
            let requested_policy = if spec.autostart || spec.restart_policy != RestartPolicy::Never
            {
                Some(spec.restart_policy)
            } else {
                None
            };
            let (autostart, restart_policy) =
                resolve_autostart_policy(spec.kind, spec.autostart, requested_policy)?;
            let arguments = spec
                .run_options
                .arguments
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            let record = PersistedFlow {
                name: spec.name.clone(),
                kind: spec.kind,
                executable: spec.executable,
                definition: None,
                build_dir: None,
                locked: false,
                telemetry: true,
                compile_mode: ProtocolCompileMode::Static,
                bundle_actors: false,
                arguments,
                inputs: spec.run_options.inputs,
                inputs_file: spec.run_options.inputs_file,
                verbose: spec.run_options.verbose,
                chat_db: spec.chat_db,
                chat_profile: spec.chat_profile,
                max_concurrent_runs: spec.max_concurrent_runs,
                max_active_sessions: spec.max_active_sessions,
                autostart,
                restart_policy,
                registered_at_ms: unix_ms(),
            };
            let backend = hub.open_flow_backend(&record)?;
            let old = {
                let mut state = hub.state.write().expect("registry write lock");
                state
                    .flows
                    .insert(record.name.clone(), RegisteredFlow { record, backend })
            };
            if let Some(old) = old {
                old.backend.shutdown();
            }
            changed = true;
        }

        if changed {
            hub.persist_registry()?;
        }

        hub.schedules.start_worker(Arc::downgrade(&hub));
        Ok(hub)
    }

    /// Wrap a single `WorkflowHub` so `mf run <exe> --serve/--tui` shares the unified server stack.
    pub fn single_workflow(hub: Arc<WorkflowHub>) -> Arc<Self> {
        let executable = hub.executable().to_path_buf();
        let observation_store = hub.observation_store().cloned();
        let name = derive_flow_name(&executable);
        let (global_tx, _) = broadcast::channel(64);
        let (runs_tx, _) = broadcast::channel(64);
        let record = PersistedFlow {
            name: name.clone(),
            kind: FlowKind::Workflow,
            executable,
            definition: None,
            build_dir: None,
            locked: false,
            telemetry: true,
            compile_mode: ProtocolCompileMode::Static,
            bundle_actors: false,
            arguments: Vec::new(),
            inputs: None,
            inputs_file: None,
            verbose: 0,
            chat_db: None,
            chat_profile: None,
            max_concurrent_runs: None,
            max_active_sessions: None,
            autostart: hub.autostart(),
            restart_policy: hub.restart_policy(),
            registered_at_ms: unix_ms(),
        };
        let mut flows = BTreeMap::new();
        flows.insert(
            name.clone(),
            RegisteredFlow {
                record,
                backend: FlowBackend::Workflow(hub),
            },
        );
        let schedules = ScheduleHub::open(None).expect("in-memory schedule hub");
        let hub = Arc::new(Self {
            mode: ServerMode::Workflow,
            allow_dynamic_flows: false,
            primary_flow: Some(name),
            default_max_concurrent_runs: DEFAULT_MAX_CONCURRENT_RUNS,
            default_max_active_sessions: DEFAULT_MAX_ACTIVE_SESSIONS,
            max_observation_bytes: DEFAULT_MAX_OBSERVATION_BYTES,
            restart_initial_backoff: DEFAULT_RESTART_INITIAL_BACKOFF,
            restart_max_backoff: DEFAULT_RESTART_MAX_BACKOFF,
            restart_backoff_reset_after: DEFAULT_RESTART_BACKOFF_RESET_AFTER,
            startup_cli_flows: BTreeSet::new(),
            support_packages: crate::support_packages(),
            default_compile_mode: CompilerMode::Static,
            actor_hub: Arc::new(ActorHub::new()),
            storage: StorageBacking {
                persist_dir: None,
                ephemeral_dir: None,
                _lock_file: None,
            },
            observation_store,
            schedules,
            state: RwLock::new(RegistryState {
                closed: false,
                flows,
            }),
            in_progress: Arc::new(Mutex::new(BTreeSet::new())),
            global_tx,
            runs_tx,
        });
        hub.schedules.start_worker(Arc::downgrade(&hub));
        hub
    }

    /// Wrap a single `ChatHub` so `mf run <exe> --chat [--serve|--web]` shares the unified server stack.
    pub fn single_chat(hub: Arc<ChatHub>) -> Arc<Self> {
        let executable = hub.executable().to_path_buf();
        let name = derive_flow_name(&executable);
        let (global_tx, _) = broadcast::channel(64);
        let (runs_tx, _) = broadcast::channel(64);
        let record = PersistedFlow {
            name: name.clone(),
            kind: FlowKind::Chat,
            executable,
            definition: None,
            build_dir: None,
            locked: false,
            telemetry: true,
            compile_mode: ProtocolCompileMode::Static,
            bundle_actors: false,
            arguments: Vec::new(),
            inputs: None,
            inputs_file: None,
            verbose: 0,
            chat_db: None,
            chat_profile: None,
            max_concurrent_runs: None,
            max_active_sessions: None,
            autostart: false,
            restart_policy: RestartPolicy::Never,
            registered_at_ms: unix_ms(),
        };
        let mut flows = BTreeMap::new();
        flows.insert(
            name.clone(),
            RegisteredFlow {
                record,
                backend: FlowBackend::Chat(hub),
            },
        );
        let schedules = ScheduleHub::open(None).expect("in-memory schedule hub");
        let hub = Arc::new(Self {
            mode: ServerMode::Chat,
            allow_dynamic_flows: false,
            primary_flow: Some(name),
            default_max_concurrent_runs: DEFAULT_MAX_CONCURRENT_RUNS,
            default_max_active_sessions: DEFAULT_MAX_ACTIVE_SESSIONS,
            max_observation_bytes: DEFAULT_MAX_OBSERVATION_BYTES,
            restart_initial_backoff: DEFAULT_RESTART_INITIAL_BACKOFF,
            restart_max_backoff: DEFAULT_RESTART_MAX_BACKOFF,
            restart_backoff_reset_after: DEFAULT_RESTART_BACKOFF_RESET_AFTER,
            startup_cli_flows: BTreeSet::new(),
            support_packages: crate::support_packages(),
            default_compile_mode: CompilerMode::Static,
            actor_hub: Arc::new(ActorHub::new()),
            storage: StorageBacking {
                persist_dir: None,
                ephemeral_dir: None,
                _lock_file: None,
            },
            observation_store: None,
            schedules,
            state: RwLock::new(RegistryState {
                closed: false,
                flows,
            }),
            in_progress: Arc::new(Mutex::new(BTreeSet::new())),
            global_tx,
            runs_tx,
        });
        hub.schedules.start_worker(Arc::downgrade(&hub));
        hub
    }

    pub fn mode(&self) -> ServerMode {
        self.mode
    }

    /// Launch supervised runs for all registered workflow flows with `autostart: true`.
    ///
    /// Called by `RunningServer::start_multi_flow` after listeners are bound. Failures for
    /// flows supplied on the startup CLI fail startup; failures for persisted flows warn and
    /// leave the flow registered so the rest of the server stays available.
    pub fn start_autostart_flows(&self) -> Result<(), MultiFlowHubError> {
        let targets: Vec<(String, Arc<WorkflowHub>)> = {
            let state = self.state.read().expect("registry read lock");
            ensure!(!state.closed, ClosedSnafu);
            state
                .flows
                .iter()
                .filter_map(|(name, entry)| {
                    if !entry.record.autostart {
                        return None;
                    }
                    match &entry.backend {
                        FlowBackend::Workflow(hub) => Some((name.clone(), Arc::clone(hub))),
                        FlowBackend::Chat(_) => None,
                    }
                })
                .collect()
        };
        for (name, wf_hub) in targets {
            if let Err(err) = wf_hub.start_autostart() {
                if self.startup_cli_flows.contains(&name) {
                    return Err(err.into());
                }
                eprintln!("warning: could not autostart persisted flow `{name}`: {err}");
            }
        }
        Ok(())
    }

    pub fn subscribe_global(&self) -> broadcast::Receiver<WsServerMessage> {
        match self.mode {
            ServerMode::Chat => self
                .primary_chat_hub()
                .map(|hub| hub.subscribe_global())
                .unwrap_or_else(|| self.global_tx.subscribe()),
            ServerMode::Workflow | ServerMode::MultiFlow => self.global_tx.subscribe(),
        }
    }

    pub fn emit_global(&self, event: GlobalEvent) {
        let msg = WsServerMessage::GlobalEvent { event };
        if self.mode == ServerMode::Chat
            && let Some(hub) = self.primary_chat_hub()
        {
            hub.emit_global(msg);
            return;
        }
        let _ = self.global_tx.send(msg);
    }

    pub fn subscribe_runs(&self) -> broadcast::Receiver<WsServerMessage> {
        match self.mode {
            ServerMode::Workflow => self
                .primary_workflow_hub()
                .map(|hub| hub.subscribe_events())
                .unwrap_or_else(|| self.runs_tx.subscribe()),
            ServerMode::Chat | ServerMode::MultiFlow => self.runs_tx.subscribe(),
        }
    }

    pub fn primary_workflow_hub(&self) -> Option<Arc<WorkflowHub>> {
        let name = self.primary_flow.as_deref()?;
        let state = self.state.read().expect("registry read lock");
        match state.flows.get(name)?.backend {
            FlowBackend::Workflow(ref hub) => Some(Arc::clone(hub)),
            FlowBackend::Chat(_) => None,
        }
    }

    pub fn primary_chat_hub(&self) -> Option<Arc<ChatHub>> {
        let name = self.primary_flow.as_deref()?;
        let state = self.state.read().expect("registry read lock");
        match state.flows.get(name)?.backend {
            FlowBackend::Chat(ref hub) => Some(Arc::clone(hub)),
            FlowBackend::Workflow(_) => None,
        }
    }

    pub fn server_info(&self) -> ServerInfo {
        match self.mode {
            ServerMode::Workflow => self
                .primary_workflow_hub()
                .expect("workflow mode has primary hub")
                .server_info(),
            ServerMode::Chat => self
                .primary_chat_hub()
                .expect("chat mode has primary hub")
                .server_info(),
            ServerMode::MultiFlow => {
                let flows = self.list_flows();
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
        }
    }

    pub fn list_flows(&self) -> Vec<FlowInfo> {
        let state = self.state.read().expect("registry read lock");
        state.flows.values().map(RegisteredFlow::info).collect()
    }

    pub fn get_flow(&self, name: &str) -> Result<FlowInfo, MultiFlowHubError> {
        let state = self.state.read().expect("registry read lock");
        let entry = state.flows.get(name).ok_or_else(|| {
            FlowNotFoundSnafu {
                name: name.to_owned(),
            }
            .build()
        })?;
        Ok(entry.info())
    }

    pub fn workflow_hub(&self, name: &str) -> Result<Arc<WorkflowHub>, MultiFlowHubError> {
        let state = self.state.read().expect("registry read lock");
        let entry = state.flows.get(name).ok_or_else(|| {
            FlowNotFoundSnafu {
                name: name.to_owned(),
            }
            .build()
        })?;
        match &entry.backend {
            FlowBackend::Workflow(hub) => Ok(Arc::clone(hub)),
            FlowBackend::Chat(_) => FlowKindMismatchSnafu {
                name: name.to_owned(),
                expected: FlowKind::Workflow,
                actual: FlowKind::Chat,
            }
            .fail(),
        }
    }

    pub fn chat_hub(&self, name: &str) -> Result<Arc<ChatHub>, MultiFlowHubError> {
        let state = self.state.read().expect("registry read lock");
        let entry = state.flows.get(name).ok_or_else(|| {
            FlowNotFoundSnafu {
                name: name.to_owned(),
            }
            .build()
        })?;
        match &entry.backend {
            FlowBackend::Chat(hub) => Ok(Arc::clone(hub)),
            FlowBackend::Workflow(_) => FlowKindMismatchSnafu {
                name: name.to_owned(),
                expected: FlowKind::Chat,
                actual: FlowKind::Workflow,
            }
            .fail(),
        }
    }

    /// Resolve a workflow hub for top-level `/api/v1/runs` requests.
    pub fn resolve_workflow_for_start(
        &self,
        flow: Option<&str>,
    ) -> Result<Arc<WorkflowHub>, MultiFlowHubError> {
        if let Some(name) = flow {
            return self.workflow_hub(name);
        }
        if let Some(hub) = self.primary_workflow_hub() {
            return Ok(hub);
        }
        let state = self.state.read().expect("registry read lock");
        let mut workflow_hubs = state
            .flows
            .values()
            .filter_map(|entry| match &entry.backend {
                FlowBackend::Workflow(hub) => Some(Arc::clone(hub)),
                FlowBackend::Chat(_) => None,
            });
        match (workflow_hubs.next(), workflow_hubs.next()) {
            (Some(hub), None) => Ok(hub),
            (None, _) => InvalidRequestSnafu {
                reason: "no workflow flows are registered on this server".to_owned(),
            }
            .fail(),
            (Some(_), Some(_)) => InvalidRequestSnafu {
                reason: "multiple workflow flows are registered; specify `flow` or use /api/v1/flows/{flow}/runs".to_owned(),
            }
            .fail(),
        }
    }

    /// Start a run on a specific flow, rejecting mismatched `request.flow` if provided.
    pub fn start_flow_run(
        &self,
        flow: &str,
        mut request: StartRunRequest,
    ) -> Result<RunSummary, MultiFlowHubError> {
        if let Some(body_flow) = request.flow.as_deref()
            && body_flow != flow
        {
            return InvalidRequestSnafu {
                reason: format!("request flow `{body_flow}` does not match route flow `{flow}`"),
            }
            .fail();
        }
        request.flow = None;
        let hub = self.workflow_hub(flow)?;
        Ok(hub.start_run(request, false)?)
    }

    pub fn list_all_runs(&self) -> Vec<RunSummary> {
        let hubs: Vec<Arc<WorkflowHub>> = {
            let state = self.state.read().expect("registry read lock");
            state
                .flows
                .values()
                .filter_map(|entry| match &entry.backend {
                    FlowBackend::Workflow(hub) => Some(Arc::clone(hub)),
                    FlowBackend::Chat(_) => None,
                })
                .collect()
        };
        let mut runs = Vec::new();
        let mut seen = BTreeSet::new();
        for hub in hubs {
            for run in hub.list_runs() {
                if seen.insert(run.run_id.clone()) {
                    runs.push(run);
                }
            }
        }
        if let Some(store) = &self.observation_store
            && let Ok(persisted) = store.list_workflow_runs(None, store.max_retained_runs())
        {
            for run in persisted {
                if seen.insert(run.run_id.clone()) {
                    runs.push(run);
                }
            }
        }
        runs.sort_by(|a, b| {
            b.created_at_ms
                .cmp(&a.created_at_ms)
                .then_with(|| a.run_id.cmp(&b.run_id))
        });
        runs
    }

    pub fn get_run(&self, run_id: &str) -> Result<RunSummary, MultiFlowHubError> {
        if let Ok(hub) = self.find_workflow_hub_for_run(run_id) {
            return Ok(hub.get_run(run_id)?);
        }
        if let Some(store) = &self.observation_store
            && let Some(summary) = store.get_workflow_run(run_id, None)?
        {
            return Ok(summary);
        }
        RunNotFoundSnafu {
            run_id: run_id.to_owned(),
        }
        .fail()
    }

    pub fn get_run_output(&self, run_id: &str) -> Result<RunOutputReply, MultiFlowHubError> {
        if let Ok(hub) = self.find_workflow_hub_for_run(run_id) {
            return Ok(hub.get_run_output(run_id)?);
        }
        if let Some(store) = &self.observation_store
            && let Some(output) = store.get_workflow_run_output(run_id, None)?
        {
            return Ok(output);
        }
        RunNotFoundSnafu {
            run_id: run_id.to_owned(),
        }
        .fail()
    }

    pub fn query_run_spans(
        &self,
        run_id: &str,
        flow: Option<&str>,
        filter: &SpanQuery,
    ) -> Result<RunSpansReply, MultiFlowHubError> {
        if let Some(flow_name) = flow {
            self.ensure_flow_exists(flow_name)?;
        }
        if let Some(store) = &self.observation_store {
            let (spans, has_more) = store.query_spans(run_id, flow, filter)?.ok_or_else(|| {
                RunNotFoundSnafu {
                    run_id: run_id.to_owned(),
                }
                .build()
            })?;
            return Ok(RunSpansReply {
                run_id: run_id.to_owned(),
                spans,
                has_more,
            });
        }
        if let Some(flow_name) = flow {
            self.workflow_hub(flow_name)?.get_run(run_id)?;
        } else {
            self.get_run(run_id)?;
        }
        Ok(RunSpansReply {
            run_id: run_id.to_owned(),
            spans: Vec::new(),
            has_more: false,
        })
    }

    pub fn query_run_logs(
        &self,
        run_id: &str,
        flow: Option<&str>,
        filter: &LogQuery,
    ) -> Result<RunLogsReply, MultiFlowHubError> {
        if let Some(flow_name) = flow {
            self.ensure_flow_exists(flow_name)?;
        }
        if let Some(store) = &self.observation_store {
            let (logs, has_more) = store.query_logs(run_id, flow, filter)?.ok_or_else(|| {
                RunNotFoundSnafu {
                    run_id: run_id.to_owned(),
                }
                .build()
            })?;
            return Ok(RunLogsReply {
                run_id: run_id.to_owned(),
                logs,
                has_more,
            });
        }
        if let Some(flow_name) = flow {
            self.workflow_hub(flow_name)?.get_run(run_id)?;
        } else {
            self.get_run(run_id)?;
        }
        Ok(RunLogsReply {
            run_id: run_id.to_owned(),
            logs: Vec::new(),
            has_more: false,
        })
    }

    pub fn find_workflow_hub_for_run(
        &self,
        run_id: &str,
    ) -> Result<Arc<WorkflowHub>, MultiFlowHubError> {
        if let Some(hub) = self.primary_workflow_hub() {
            return Ok(hub);
        }
        let hubs: Vec<Arc<WorkflowHub>> = {
            let state = self.state.read().expect("registry read lock");
            state
                .flows
                .values()
                .filter_map(|entry| match &entry.backend {
                    FlowBackend::Workflow(hub) => Some(Arc::clone(hub)),
                    FlowBackend::Chat(_) => None,
                })
                .collect()
        };
        for hub in hubs {
            if hub.get_run(run_id).is_ok() {
                return Ok(hub);
            }
        }
        RunNotFoundSnafu {
            run_id: run_id.to_owned(),
        }
        .fail()
    }

    pub fn find_chat_hub_for_session(
        &self,
        session_id: &str,
    ) -> Result<Arc<ChatHub>, MultiFlowHubError> {
        if let Some(hub) = self.primary_chat_hub() {
            return Ok(hub);
        }
        let hubs: Vec<Arc<ChatHub>> = {
            let state = self.state.read().expect("registry read lock");
            state
                .flows
                .values()
                .filter_map(|entry| match &entry.backend {
                    FlowBackend::Chat(hub) => Some(Arc::clone(hub)),
                    FlowBackend::Workflow(_) => None,
                })
                .collect()
        };
        for hub in hubs {
            if hub.database().session(session_id).is_ok() {
                return Ok(hub);
            }
        }
        SessionNotFoundSnafu {
            session_id: session_id.to_owned(),
        }
        .fail()
    }

    pub fn observation_buffer_for_run(&self, run_id: &str) -> Option<ObservationBuffer> {
        let hubs: Vec<Arc<WorkflowHub>> = {
            let state = self.state.read().expect("registry read lock");
            state
                .flows
                .values()
                .filter_map(|entry| match &entry.backend {
                    FlowBackend::Workflow(hub) => Some(Arc::clone(hub)),
                    FlowBackend::Chat(_) => None,
                })
                .collect()
        };
        for hub in hubs {
            if let Some(buf) = hub.observation_buffer(run_id) {
                return Some(buf);
            }
        }
        self.observation_store
            .as_ref()
            .and_then(|store| store.load_replay_data(run_id).ok().flatten())
            .map(|data| ObservationBuffer::from_persisted(data, self.max_observation_bytes))
    }

    pub fn subscribe_session_observation(
        &self,
        session_id: &str,
    ) -> Option<(
        Option<ObservationBuffer>,
        broadcast::Receiver<ObservationBuffer>,
    )> {
        if let Some(hub) = self.primary_chat_hub() {
            return Some(hub.subscribe_session_observation(session_id));
        }
        let hub = self.find_chat_hub_for_session(session_id).ok()?;
        Some(hub.subscribe_session_observation(session_id))
    }

    pub fn register_flow(
        &self,
        request: RegisterFlowRequest,
    ) -> Result<FlowInfo, MultiFlowHubError> {
        ensure!(self.allow_dynamic_flows, DynamicFlowsDisabledSnafu);
        validate_flow_name(&request.name)?;
        ensure!(
            !request.executable.trim().is_empty(),
            InvalidRequestSnafu {
                reason: "executable path must not be empty".to_owned(),
            }
        );

        let (autostart, restart_policy) =
            resolve_autostart_policy(request.kind, request.autostart, request.restart_policy)?;

        let _guard = self.begin_flow_mutation(&request.name, request.replace)?;

        let record = PersistedFlow {
            name: request.name.clone(),
            kind: request.kind,
            executable: PathBuf::from(&request.executable),
            definition: None,
            build_dir: None,
            locked: false,
            telemetry: true,
            compile_mode: ProtocolCompileMode::Static,
            bundle_actors: false,
            arguments: request.arguments,
            inputs: request.inputs,
            inputs_file: request.inputs_file.map(PathBuf::from),
            verbose: request.verbose,
            chat_db: request.chat_db.map(PathBuf::from),
            chat_profile: request.chat_profile,
            max_concurrent_runs: request.max_concurrent_runs,
            max_active_sessions: request.max_active_sessions,
            autostart,
            restart_policy,
            registered_at_ms: unix_ms(),
        };

        self.install_flow(record, request.replace)
    }

    pub fn compile_and_register_flow(
        &self,
        request: CompileFlowRequest,
    ) -> Result<FlowInfo, MultiFlowHubError> {
        ensure!(self.allow_dynamic_flows, DynamicFlowsDisabledSnafu);
        validate_flow_name(&request.name)?;
        let (autostart, restart_policy) =
            resolve_autostart_policy(request.kind, request.autostart, request.restart_policy)?;
        match (&request.definition_path, &request.definition) {
            (Some(_), Some(_)) | (None, None) => {
                return InvalidRequestSnafu {
                    reason: "specify exactly one of `definition_path` or `definition`".to_owned(),
                }
                .fail();
            }
            _ => {}
        }

        let _guard = self.begin_flow_mutation(&request.name, request.replace)?;

        let work_root = self
            .storage
            .work_root()
            .expect("multi-flow server always has a storage root");

        let definition_path = if let Some(path) = request.definition_path {
            ensure!(
                !path.trim().is_empty(),
                InvalidRequestSnafu {
                    reason: "definition_path must not be empty".to_owned(),
                }
            );
            PathBuf::from(path)
        } else {
            let def_dir = work_root.join("definitions");
            fs::create_dir_all(&def_dir).context(PersistenceIoSnafu {
                path: def_dir.clone(),
            })?;
            let path = def_dir.join(format!("{}.json", request.name));
            let bytes =
                serde_json::to_vec_pretty(request.definition.as_ref().expect("inline definition"))
                    .context(PersistenceJsonSnafu { path: path.clone() })?;
            write_private_atomic(&def_dir, &path, &bytes)?;
            path
        };

        let output_path = match request.output {
            Some(path) if !path.trim().is_empty() => PathBuf::from(path),
            _ => {
                let artifacts_dir = work_root.join("artifacts").join(&request.name);
                fs::create_dir_all(&artifacts_dir).context(PersistenceIoSnafu {
                    path: artifacts_dir.clone(),
                })?;
                artifacts_dir.join("runner")
            }
        };

        let resolved_mode = request
            .mode
            .map(protocol_to_compiler_mode)
            .unwrap_or(self.default_compile_mode);
        let persisted_mode = compiler_to_protocol_mode(resolved_mode);
        let explicit_build_dir = request
            .build_dir
            .as_deref()
            .filter(|path| !path.trim().is_empty())
            .map(PathBuf::from);
        let static_build_dir = explicit_build_dir
            .clone()
            .unwrap_or_else(|| work_root.join("builds").join(&request.name));
        let build_dir_arg = match resolved_mode {
            CompilerMode::Static => Some(static_build_dir.as_path()),
            // In actor mode, let the compiler reuse the shared Thin Runner cache unless overridden.
            CompilerMode::Actor => explicit_build_dir.as_deref(),
        };

        compile_project_with_mode(
            &CompileRequest {
                definition: &definition_path,
                output: &output_path,
                locked: request.locked,
                build_dir: build_dir_arg,
                support: &self.support_packages,
            },
            &RunnerOptions {
                telemetry: request.telemetry,
            },
            resolved_mode,
            &ActorCompileOptions {
                bundle_actors: request.bundle_actors,
                register_core: Some(mfn_core::register_into),
                ..Default::default()
            },
        )
        .context(CompileSnafu {
            name: request.name.clone(),
        })?;

        let record = PersistedFlow {
            name: request.name.clone(),
            kind: request.kind,
            executable: output_path,
            definition: Some(definition_path),
            build_dir: match resolved_mode {
                CompilerMode::Static => Some(static_build_dir),
                CompilerMode::Actor => explicit_build_dir,
            },
            locked: request.locked,
            telemetry: request.telemetry,
            compile_mode: persisted_mode,
            bundle_actors: request.bundle_actors,
            arguments: request.arguments,
            inputs: request.inputs,
            inputs_file: request.inputs_file.map(PathBuf::from),
            verbose: request.verbose,
            chat_db: request.chat_db.map(PathBuf::from),
            chat_profile: request.chat_profile,
            max_concurrent_runs: request.max_concurrent_runs,
            max_active_sessions: request.max_active_sessions,
            autostart,
            restart_policy,
            registered_at_ms: unix_ms(),
        };

        self.install_flow(record, request.replace)
    }

    pub fn unregister_flow(&self, name: &str) -> Result<UnregisterFlowReply, MultiFlowHubError> {
        ensure!(self.allow_dynamic_flows, DynamicFlowsDisabledSnafu);
        let _guard = self.acquire_in_progress(name)?;

        let removed = {
            let mut state = self.state.write().expect("registry write lock");
            ensure!(!state.closed, ClosedSnafu);
            state.flows.remove(name).ok_or_else(|| {
                FlowNotFoundSnafu {
                    name: name.to_owned(),
                }
                .build()
            })?
        };

        self.persist_registry()?;
        removed.backend.shutdown();

        let _ = self.global_tx.send(WsServerMessage::GlobalEvent {
            event: GlobalEvent::FlowUnregistered {
                name: name.to_owned(),
            },
        });

        Ok(UnregisterFlowReply {
            name: name.to_owned(),
            removed: true,
        })
    }

    pub fn reload_flow(
        &self,
        name: &str,
        session_id: Option<&str>,
        recompile: bool,
    ) -> Result<FlowReloadReply, MultiFlowHubError> {
        let _guard = self.acquire_in_progress(name)?;
        let (backend, compile_spec) = {
            let state = self.state.read().expect("registry read lock");
            ensure!(!state.closed, ClosedSnafu);
            let entry = state.flows.get(name).ok_or_else(|| {
                FlowNotFoundSnafu {
                    name: name.to_owned(),
                }
                .build()
            })?;
            let spec = if recompile {
                let def = entry.record.definition.clone().ok_or_else(|| {
                    InvalidRequestSnafu {
                        reason: format!(
                            "flow `{name}` was not compiled from a definition; cannot recompile"
                        ),
                    }
                    .build()
                })?;
                Some((
                    def,
                    entry.record.executable.clone(),
                    entry.record.build_dir.clone(),
                    entry.record.locked,
                    entry.record.telemetry,
                    protocol_to_compiler_mode(entry.record.compile_mode),
                    entry.record.bundle_actors,
                ))
            } else {
                None
            };
            (entry.backend.clone(), spec)
        };

        if let Some((definition, output, build_dir, locked, telemetry, mode, bundle_actors)) =
            compile_spec
        {
            compile_project_with_mode(
                &CompileRequest {
                    definition: &definition,
                    output: &output,
                    locked,
                    build_dir: build_dir.as_deref(),
                    support: &self.support_packages,
                },
                &RunnerOptions { telemetry },
                mode,
                &ActorCompileOptions {
                    bundle_actors,
                    register_core: Some(mfn_core::register_into),
                    ..Default::default()
                },
            )
            .context(CompileSnafu {
                name: name.to_owned(),
            })?;
        }

        let reply: ReloadReply = match &backend {
            FlowBackend::Workflow(hub) => hub.reload()?,
            FlowBackend::Chat(hub) => hub.reload(session_id)?,
        };
        let info = self.get_flow(name)?;

        let _ = self.global_tx.send(WsServerMessage::GlobalEvent {
            event: GlobalEvent::FlowReloaded {
                flow: Box::new(info.clone()),
                warning: reply.warning.clone(),
            },
        });

        Ok(FlowReloadReply {
            flow: name.to_owned(),
            disposition: reply.disposition,
            info: Some(Box::new(info)),
            warning: reply.warning,
        })
    }

    pub fn create_schedule(
        &self,
        route_flow: Option<&str>,
        request: CreateScheduleRequest,
    ) -> Result<ScheduleInfo, MultiFlowHubError> {
        let (flow_name, flow_kind) =
            self.resolve_flow_for_schedule(route_flow, request.flow.as_deref())?;
        let info = self.schedules.create(flow_name, flow_kind, request)?;
        self.emit_global(GlobalEvent::ScheduleCreated {
            schedule: Box::new(info.clone()),
        });
        Ok(info)
    }

    pub fn list_schedules(
        &self,
        route_flow: Option<&str>,
        enabled: Option<bool>,
    ) -> Result<ScheduleListReply, MultiFlowHubError> {
        if let Some(flow) = route_flow {
            self.ensure_flow_exists(flow)?;
        }
        Ok(self.schedules.list(route_flow, enabled))
    }

    pub fn get_schedule(
        &self,
        route_flow: Option<&str>,
        schedule_id: &str,
    ) -> Result<ScheduleInfo, MultiFlowHubError> {
        if let Some(flow) = route_flow {
            self.ensure_flow_exists(flow)?;
        }
        self.schedules.get(schedule_id, route_flow)
    }

    pub fn update_schedule(
        &self,
        route_flow: Option<&str>,
        schedule_id: &str,
        request: UpdateScheduleRequest,
    ) -> Result<ScheduleInfo, MultiFlowHubError> {
        if let Some(flow) = route_flow {
            self.ensure_flow_exists(flow)?;
        }
        let info = self.schedules.update(schedule_id, route_flow, request)?;
        self.emit_global(GlobalEvent::ScheduleUpdated {
            schedule: Box::new(info.clone()),
        });
        Ok(info)
    }

    pub fn delete_schedule(
        &self,
        route_flow: Option<&str>,
        schedule_id: &str,
    ) -> Result<DeleteScheduleReply, MultiFlowHubError> {
        if let Some(flow) = route_flow {
            self.ensure_flow_exists(flow)?;
        }
        let (reply, flow) = self
            .schedules
            .delete_returning_flow(schedule_id, route_flow)?;
        self.emit_global(GlobalEvent::ScheduleDeleted {
            id: reply.id.clone(),
            flow,
        });
        Ok(reply)
    }

    fn ensure_flow_exists(&self, flow: &str) -> Result<FlowKind, MultiFlowHubError> {
        let state = self.state.read().expect("registry read lock");
        let entry = state.flows.get(flow).ok_or_else(|| {
            FlowNotFoundSnafu {
                name: flow.to_owned(),
            }
            .build()
        })?;
        Ok(entry.backend.kind())
    }

    fn resolve_flow_for_schedule(
        &self,
        route_flow: Option<&str>,
        body_flow: Option<&str>,
    ) -> Result<(String, FlowKind), MultiFlowHubError> {
        if let (Some(route), Some(body)) = (route_flow, body_flow)
            && route != body
        {
            return InvalidRequestSnafu {
                reason: format!("request flow `{body}` does not match route flow `{route}`"),
            }
            .fail();
        }
        if let Some(name) = route_flow.or(body_flow) {
            let kind = self.ensure_flow_exists(name)?;
            return Ok((name.to_owned(), kind));
        }
        if let Some(primary) = self.primary_flow.as_deref() {
            let kind = self.ensure_flow_exists(primary)?;
            return Ok((primary.to_owned(), kind));
        }
        let state = self.state.read().expect("registry read lock");
        let mut iter = state.flows.iter();
        match (iter.next(), iter.next()) {
            (Some((name, entry)), None) => Ok((name.clone(), entry.backend.kind())),
            (None, _) => InvalidRequestSnafu {
                reason: "no flows are registered on this server".to_owned(),
            }
            .fail(),
            (Some(_), Some(_)) => InvalidRequestSnafu {
                reason: "multiple flows are registered; specify `flow` or use /api/v1/flows/{flow}/schedules"
                    .to_owned(),
            }
            .fail(),
        }
    }

    /// Returns the shared resident `ActorHub` supervising Node Actors across all hosted flows.
    pub fn actor_hub(&self) -> &Arc<ActorHub> {
        &self.actor_hub
    }

    pub fn shutdown(&self) {
        self.schedules.shutdown();
        let removed: Vec<RegisteredFlow> = {
            let mut state = self.state.write().expect("registry write lock");
            if state.closed {
                return;
            }
            state.closed = true;
            std::mem::take(&mut state.flows).into_values().collect()
        };
        for flow in removed {
            flow.backend.shutdown();
        }
        self.actor_hub.shutdown();
    }

    fn acquire_in_progress(&self, name: &str) -> Result<InProgressGuard, MultiFlowHubError> {
        let mut set = self.in_progress.lock().expect("in-progress lock");
        ensure!(
            set.insert(name.to_owned()),
            FlowInProgressSnafu {
                name: name.to_owned(),
            }
        );
        Ok(InProgressGuard {
            set: Arc::clone(&self.in_progress),
            name: name.to_owned(),
        })
    }

    fn begin_flow_mutation(
        &self,
        name: &str,
        replace: bool,
    ) -> Result<InProgressGuard, MultiFlowHubError> {
        let guard = self.acquire_in_progress(name)?;
        let state = self.state.read().expect("registry read lock");
        ensure!(!state.closed, ClosedSnafu);
        if !replace && state.flows.contains_key(name) {
            return FlowAlreadyExistsSnafu {
                name: name.to_owned(),
            }
            .fail();
        }
        Ok(guard)
    }

    fn install_flow(
        &self,
        record: PersistedFlow,
        replace: bool,
    ) -> Result<FlowInfo, MultiFlowHubError> {
        // When replacing an existing chat flow that owns the same SQLite DB file, shut down the old
        // hub first so SQLite lock ownership transfers cleanly without contention.
        let existing_for_replace = if replace {
            let mut state = self.state.write().expect("registry write lock");
            ensure!(!state.closed, ClosedSnafu);
            state.flows.remove(&record.name)
        } else {
            None
        };
        if let Some(old) = &existing_for_replace {
            old.backend.shutdown();
        }

        let backend = match self.open_flow_backend(&record) {
            Ok(backend) => backend,
            Err(err) => {
                // Roll back the removed flow if re-opening the replacement failed.
                if let Some(old) = existing_for_replace {
                    self.restore_rolled_back_flow(old.record);
                }
                return Err(err);
            }
        };

        let autostart_hub = if record.autostart {
            match &backend {
                FlowBackend::Workflow(hub) => Some(Arc::clone(hub)),
                FlowBackend::Chat(_) => None,
            }
        } else {
            None
        };
        let entry = RegisteredFlow { record, backend };
        let info = entry.info();
        {
            let mut state = self.state.write().expect("registry write lock");
            if state.closed {
                entry.backend.shutdown();
                return ClosedSnafu.fail();
            }
            if !replace && state.flows.contains_key(&info.name) {
                entry.backend.shutdown();
                return FlowAlreadyExistsSnafu {
                    name: info.name.clone(),
                }
                .fail();
            }
            state.flows.insert(info.name.clone(), entry);
        }

        if let Some(wf_hub) = autostart_hub
            && let Err(err) = wf_hub.start_autostart()
        {
            let failed = {
                let mut state = self.state.write().expect("registry write lock");
                state.flows.remove(&info.name)
            };
            if let Some(failed) = failed {
                failed.backend.shutdown();
            }
            if let Some(old) = existing_for_replace {
                self.restore_rolled_back_flow(old.record);
            }
            let _ = self.persist_registry();
            return Err(err.into());
        }

        self.persist_registry()?;
        let _ = self.global_tx.send(WsServerMessage::GlobalEvent {
            event: GlobalEvent::FlowRegistered {
                flow: Box::new(info.clone()),
            },
        });
        Ok(info)
    }

    fn restore_rolled_back_flow(&self, record: PersistedFlow) {
        if let Ok(restored) = self.open_flow_backend(&record) {
            let autostart_hub = if record.autostart {
                match &restored {
                    FlowBackend::Workflow(hub) => Some(Arc::clone(hub)),
                    FlowBackend::Chat(_) => None,
                }
            } else {
                None
            };
            let inserted = {
                let mut state = self.state.write().expect("registry write lock");
                if state.closed {
                    false
                } else {
                    state.flows.insert(
                        record.name.clone(),
                        RegisteredFlow {
                            record,
                            backend: restored,
                        },
                    );
                    true
                }
            };
            if inserted && let Some(wf_hub) = autostart_hub {
                let _ = wf_hub.start_autostart();
            }
        }
    }

    fn open_flow_backend(&self, record: &PersistedFlow) -> Result<FlowBackend, MultiFlowHubError> {
        let run_options = record.run_options();
        match record.kind {
            FlowKind::Workflow => {
                let mut config = WorkflowHubConfig::new(record.executable.clone(), run_options);
                config.max_concurrent_runs = record
                    .max_concurrent_runs
                    .unwrap_or(self.default_max_concurrent_runs)
                    .max(1);
                config.max_observation_bytes = self.max_observation_bytes;
                config.autostart = record.autostart;
                config.restart_policy = record.restart_policy;
                config.restart_initial_backoff = self.restart_initial_backoff;
                config.restart_max_backoff = self.restart_max_backoff;
                config.restart_backoff_reset_after = self.restart_backoff_reset_after;
                config.flow_name = Some(record.name.clone());
                config.event_sink = Some(self.runs_tx.clone());
                config.observation_store = self.observation_store.clone();
                config.actor_hub = Some(Arc::clone(&self.actor_hub));
                let hub = WorkflowHub::open(config)?;
                Ok(FlowBackend::Workflow(hub))
            }
            FlowKind::Chat => {
                let database_path = match &record.chat_db {
                    Some(path) => path.clone(),
                    None => {
                        let root = self
                            .storage
                            .work_root()
                            .expect("multi-flow server has storage root");
                        let chat_dir = root.join("chat");
                        fs::create_dir_all(&chat_dir).context(PersistenceIoSnafu {
                            path: chat_dir.clone(),
                        })?;
                        chat_dir.join(format!("{}.sqlite", record.name))
                    }
                };
                let profile = record
                    .chat_profile
                    .clone()
                    .unwrap_or_else(|| record.name.clone());
                let chat_options = ChatOptions {
                    database_path,
                    profile,
                    run: run_options,
                };
                let mut config = ChatHubConfig::new(record.executable.clone(), chat_options);
                config.max_active_sessions = record
                    .max_active_sessions
                    .unwrap_or(self.default_max_active_sessions)
                    .max(1);
                config.max_observation_bytes = self.max_observation_bytes;
                config.flow_name = Some(record.name.clone());
                config.global_sink = Some(self.global_tx.clone());
                config.observation_store = self.observation_store.clone();
                config.actor_hub = Some(Arc::clone(&self.actor_hub));
                let hub = ChatHub::open(config)?;
                Ok(FlowBackend::Chat(hub))
            }
        }
    }

    fn persist_registry(&self) -> Result<(), MultiFlowHubError> {
        let Some(flows_path) = self.storage.flows_file() else {
            return Ok(());
        };
        let dir = self
            .storage
            .persist_dir
            .as_deref()
            .expect("persist_dir exists when flows_file exists");
        let persisted = {
            let state = self.state.read().expect("registry read lock");
            PersistedRegistry {
                version: PERSISTENCE_VERSION,
                flows: state
                    .flows
                    .values()
                    .map(|entry| entry.record.clone())
                    .collect(),
            }
        };
        let bytes = serde_json::to_vec_pretty(&persisted).context(PersistenceJsonSnafu {
            path: flows_path.clone(),
        })?;
        write_private_atomic(dir, &flows_path, &bytes)
    }
}

fn open_storage(state_dir: Option<&Path>) -> Result<StorageBacking, MultiFlowHubError> {
    match state_dir {
        Some(dir) => {
            fs::create_dir_all(dir).context(PersistenceIoSnafu {
                path: dir.to_path_buf(),
            })?;
            let lock_path = dir.join("server.lock");
            let lock_file = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&lock_path)
                .context(StateLockSnafu {
                    path: lock_path.clone(),
                })?;
            lock_file
                .try_lock_exclusive()
                .context(StateLockSnafu { path: lock_path })?;
            Ok(StorageBacking {
                persist_dir: Some(dir.to_path_buf()),
                ephemeral_dir: None,
                _lock_file: Some(lock_file),
            })
        }
        None => {
            let dir = tempfile::Builder::new()
                .prefix("mf-server-")
                .tempdir()
                .context(PersistenceIoSnafu {
                    path: PathBuf::from("<tempdir>"),
                })?;
            Ok(StorageBacking {
                persist_dir: None,
                ephemeral_dir: Some(dir),
                _lock_file: None,
            })
        }
    }
}

pub(crate) fn write_private_atomic(
    dir: &Path,
    dest: &Path,
    bytes: &[u8],
) -> Result<(), MultiFlowHubError> {
    let mut tmp = NamedTempFile::new_in(dir).context(PersistenceIoSnafu {
        path: dest.to_path_buf(),
    })?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o600)).context(
        PersistenceIoSnafu {
            path: dest.to_path_buf(),
        },
    )?;
    tmp.write_all(bytes).context(PersistenceIoSnafu {
        path: dest.to_path_buf(),
    })?;
    tmp.as_file().sync_all().context(PersistenceIoSnafu {
        path: dest.to_path_buf(),
    })?;
    tmp.persist(dest).map_err(|err| {
        PersistenceIoSnafu {
            path: dest.to_path_buf(),
        }
        .into_error(err.error)
    })?;
    Ok(())
}

/// Validate and resolve `(autostart, restart_policy)` for a flow registration.
pub fn resolve_autostart_policy(
    kind: FlowKind,
    autostart: bool,
    restart_policy: Option<RestartPolicy>,
) -> Result<(bool, RestartPolicy), MultiFlowHubError> {
    match kind {
        FlowKind::Chat => {
            ensure!(
                !autostart && restart_policy.is_none(),
                InvalidRequestSnafu {
                    reason: "autostart and restart_policy are only supported for workflow flows"
                        .to_owned(),
                }
            );
            Ok((false, RestartPolicy::Never))
        }
        FlowKind::Workflow => {
            if autostart {
                Ok((true, restart_policy.unwrap_or(RestartPolicy::OnFailure)))
            } else {
                ensure!(
                    matches!(restart_policy, None | Some(RestartPolicy::Never)),
                    InvalidRequestSnafu {
                        reason: "restart_policy other than `never` requires `autostart: true`"
                            .to_owned(),
                    }
                );
                Ok((false, RestartPolicy::Never))
            }
        }
    }
}

/// Validate a URL-safe, filesystem-safe flow name.
pub fn validate_flow_name(name: &str) -> Result<(), MultiFlowHubError> {
    ensure!(
        !name.is_empty() && name.len() <= 64,
        InvalidNameSnafu {
            name: name.to_owned(),
            reason: "must be 1 to 64 ASCII characters",
        }
    );
    ensure!(
        name != "compile" && name != "." && name != "..",
        InvalidNameSnafu {
            name: name.to_owned(),
            reason: "name is reserved",
        }
    );
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    ensure!(
        first_ok && rest_ok,
        InvalidNameSnafu {
            name: name.to_owned(),
            reason: "must start with an ASCII letter or digit and contain only ASCII letters, digits, '-', '_', or '.'",
        }
    );
    Ok(())
}

/// Derive a valid flow name from an executable file path (for single-flow mode or `--flow <PATH>`).
pub fn derive_flow_name(path: &Path) -> String {
    let raw = path
        .file_stem()
        .or_else(|| path.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    if validate_flow_name(&sanitized).is_ok() {
        sanitized
    } else {
        "default".to_owned()
    }
}

/// Parse a `--flow` / `--chat-flow` argument of the form `name=path` or `path`.
pub fn parse_flow_spec(raw: &str) -> Result<(String, PathBuf), MultiFlowHubError> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty(),
        InvalidRequestSnafu {
            reason: "flow specification must not be empty".to_owned(),
        }
    );
    if let Some((name, path)) = trimmed.split_once('=') {
        let name = name.trim();
        let path = path.trim();
        validate_flow_name(name)?;
        ensure!(
            !path.is_empty(),
            InvalidRequestSnafu {
                reason: format!("flow `{name}` requires an executable path after `=`"),
            }
        );
        Ok((name.to_owned(), PathBuf::from(path)))
    } else {
        let path = PathBuf::from(trimmed);
        let name = derive_flow_name(&path);
        Ok((name, path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_derives_flow_names() {
        assert!(validate_flow_name("alpha").is_ok());
        assert!(validate_flow_name("agent_v1.2-beta").is_ok());
        assert!(validate_flow_name("").is_err());
        assert!(validate_flow_name("compile").is_err());
        assert!(validate_flow_name(".").is_err());
        assert!(validate_flow_name("..").is_err());
        assert!(validate_flow_name("../escape").is_err());
        assert!(validate_flow_name("-leading-dash").is_err());
        assert!(validate_flow_name("has space").is_err());
        assert!(validate_flow_name(&"a".repeat(65)).is_err());

        assert_eq!(
            derive_flow_name(Path::new("/tmp/my-runner.bin")),
            "my-runner"
        );
        assert_eq!(derive_flow_name(Path::new("/tmp/compile")), "default");
        assert_eq!(
            parse_flow_spec("coder=/opt/mf/coder").unwrap(),
            ("coder".into(), PathBuf::from("/opt/mf/coder"))
        );
        assert_eq!(
            parse_flow_spec("/opt/mf/echo-runner").unwrap(),
            ("echo-runner".into(), PathBuf::from("/opt/mf/echo-runner"))
        );
        assert_eq!(derive_flow_name(Path::new("/tmp/a b@c.bin")), "a-b-c");
        assert!(parse_flow_spec("").is_err());
        assert!(parse_flow_spec("coder=").is_err());
    }

    fn elf_with_manifest(payload: &[u8]) -> Vec<u8> {
        let names = b"\0.shstrtab\0.mf_manifest\0";
        let count = 3usize;
        let table_end = 64 + count * 64;
        let payload_offset = table_end + names.len();
        let mut bytes = vec![0u8; payload_offset + payload.len()];
        bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        bytes[16..18].copy_from_slice(&2u16.to_le_bytes());
        bytes[18..20].copy_from_slice(&62u16.to_le_bytes());
        bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
        bytes[40..48].copy_from_slice(&64u64.to_le_bytes());
        bytes[52..54].copy_from_slice(&64u16.to_le_bytes());
        bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
        bytes[58..60].copy_from_slice(&64u16.to_le_bytes());
        bytes[60..62].copy_from_slice(&(count as u16).to_le_bytes());
        bytes[62..64].copy_from_slice(&1u16.to_le_bytes());
        bytes[128..132].copy_from_slice(&1u32.to_le_bytes());
        bytes[132..136].copy_from_slice(&3u32.to_le_bytes());
        bytes[152..160].copy_from_slice(&(table_end as u64).to_le_bytes());
        bytes[160..168].copy_from_slice(&(names.len() as u64).to_le_bytes());
        bytes[192..196].copy_from_slice(&11u32.to_le_bytes());
        bytes[196..200].copy_from_slice(&1u32.to_le_bytes());
        bytes[216..224].copy_from_slice(&(payload_offset as u64).to_le_bytes());
        bytes[224..232].copy_from_slice(&(payload.len() as u64).to_le_bytes());
        bytes[table_end..payload_offset].copy_from_slice(names);
        bytes[payload_offset..].copy_from_slice(payload);
        bytes
    }

    fn write_workflow_elf(path: &Path) {
        let manifest = mf_runtime::WorkflowManifest::from_graph(
            &mf_runtime::CompiledGraph {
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
                "inputs": { "params": {} },
                "stdin": {}
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(path, elf_with_manifest(&manifest.to_bytes().unwrap())).unwrap();
    }

    fn write_chat_elf(path: &Path) {
        let manifest = mf_runtime::WorkflowManifest::from_graph(
            &mf_runtime::CompiledGraph {
                definition: serde_json::from_value(serde_json::json!({
                    "version": "2026-10-03",
                    "dependencies": {},
                    "nodes": [{"id": "start", "kind": "builtin.llm", "config": {"model": "fixture"}}],
                    "outputs": [{"name": "append", "node": "start", "port": "append"}]
                }))
                .unwrap(),
                execution_order: vec!["start".into()],
                relations: Default::default(),
                children: Default::default(),
            },
            serde_json::from_value(serde_json::json!({
                "inputs": {
                    "start": {
                        "messages": {
                            "type": mf_runtime::ValueType::List(Box::new(mf_runtime::ValueType::Object)),
                            "required": true
                        }
                    }
                },
                "stdin": {}
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(path, elf_with_manifest(&manifest.to_bytes().unwrap())).unwrap();
    }

    fn reg_req(name: &str, kind: FlowKind, exe: &Path, replace: bool) -> RegisterFlowRequest {
        RegisterFlowRequest {
            name: name.into(),
            kind,
            executable: exe.display().to_string(),
            arguments: vec![],
            inputs: None,
            inputs_file: None,
            verbose: 0,
            chat_db: None,
            chat_profile: None,
            max_concurrent_runs: None,
            max_active_sessions: None,
            autostart: false,
            restart_policy: None,
            replace,
        }
    }

    #[test]
    fn error_to_reply_maps_every_variant_cleanly() {
        let wf_err: MultiFlowHubError = WorkflowHubError::Closed.into();
        assert_eq!(wf_err.to_reply().1.code, ErrorCode::Closed);
        let chat_err: MultiFlowHubError = ChatHubError::Closed.into();
        assert_eq!(chat_err.to_reply().1.code, ErrorCode::Closed);
        assert_eq!(
            MultiFlowHubError::InvalidName {
                name: "x".into(),
                reason: "bad"
            }
            .to_reply()
            .1
            .code,
            ErrorCode::BadRequest
        );
        assert_eq!(
            MultiFlowHubError::DynamicFlowsDisabled.to_reply().1.code,
            ErrorCode::BadRequest
        );
        assert_eq!(
            MultiFlowHubError::FlowNotFound { name: "x".into() }
                .to_reply()
                .1
                .code,
            ErrorCode::NotFound
        );
        assert_eq!(
            MultiFlowHubError::RunNotFound { run_id: "r".into() }
                .to_reply()
                .1
                .code,
            ErrorCode::NotFound
        );
        assert_eq!(
            MultiFlowHubError::SessionNotFound {
                session_id: "s".into()
            }
            .to_reply()
            .1
            .code,
            ErrorCode::NotFound
        );
        assert_eq!(
            MultiFlowHubError::FlowAlreadyExists { name: "x".into() }
                .to_reply()
                .1
                .code,
            ErrorCode::Conflict
        );
        assert_eq!(
            MultiFlowHubError::FlowInProgress { name: "x".into() }
                .to_reply()
                .1
                .code,
            ErrorCode::Busy
        );
        assert_eq!(
            MultiFlowHubError::Closed.to_reply().1.code,
            ErrorCode::Closed
        );
        assert_eq!(
            MultiFlowHubError::PersistenceIo {
                path: PathBuf::from("x"),
                source: io::Error::other("io")
            }
            .to_reply()
            .1
            .code,
            ErrorCode::Internal
        );
        let obs_err: MultiFlowHubError = ObservationStoreError::Io {
            path: PathBuf::from("obs.sqlite"),
            source: io::Error::other("obs"),
        }
        .into();
        assert_eq!(obs_err.to_reply().1.code, ErrorCode::Internal);
    }

    #[test]
    fn registry_lifecycle_errors_replacement_rollback_and_recovery_skip() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let wf1 = dir.path().join("wf1.elf");
        let wf2 = dir.path().join("wf2.elf");
        let chat1 = dir.path().join("chat1.elf");
        let bad_exe = dir.path().join("broken.elf");
        write_workflow_elf(&wf1);
        write_workflow_elf(&wf2);
        write_chat_elf(&chat1);
        fs::write(&bad_exe, b"not-an-elf").unwrap();

        // Seed flows.json with an invalid flow name and a missing executable to exercise startup skip.
        let seeded = serde_json::json!({
            "version": 1,
            "flows": [
                {
                    "name": "compile",
                    "kind": "workflow",
                    "executable": wf1,
                    "registered_at_ms": 1
                },
                {
                    "name": "missing-bin",
                    "kind": "workflow",
                    "executable": dir.path().join("does-not-exist"),
                    "registered_at_ms": 2
                },
                {
                    "name": "seed-wf",
                    "kind": "workflow",
                    "executable": wf1,
                    "registered_at_ms": 3
                }
            ]
        });
        fs::write(
            state_dir.join("flows.json"),
            serde_json::to_vec_pretty(&seeded).unwrap(),
        )
        .unwrap();

        // Initial flow with matching name replaces the seeded entry.
        let hub = MultiFlowHub::open(MultiFlowHubConfig {
            state_dir: Some(state_dir.clone()),
            initial_flows: vec![InitialFlowSpec {
                name: "seed-wf".into(),
                kind: FlowKind::Workflow,
                executable: wf1.clone(),
                run_options: RunOptions::default(),
                chat_db: None,
                chat_profile: None,
                max_concurrent_runs: Some(2),
                max_active_sessions: None,
                autostart: false,
                restart_policy: RestartPolicy::Never,
            }],
            ..Default::default()
        })
        .unwrap();
        assert_eq!(hub.list_flows().len(), 1);
        assert_eq!(
            FlowBackend::Workflow(hub.workflow_hub("seed-wf").unwrap()).kind(),
            FlowKind::Workflow
        );

        // Single workflow resolves automatically for top-level start_run.
        assert!(hub.resolve_workflow_for_start(None).is_ok());
        assert!(hub.resolve_workflow_for_start(Some("seed-wf")).is_ok());
        assert!(hub.resolve_workflow_for_start(Some("missing")).is_err());

        // Not-found and kind-mismatch lookups.
        assert!(matches!(
            hub.get_flow("missing"),
            Err(MultiFlowHubError::FlowNotFound { .. })
        ));
        assert!(matches!(
            hub.workflow_hub("missing"),
            Err(MultiFlowHubError::FlowNotFound { .. })
        ));
        assert!(matches!(
            hub.chat_hub("missing"),
            Err(MultiFlowHubError::FlowNotFound { .. })
        ));
        assert!(matches!(
            hub.chat_hub("seed-wf"),
            Err(MultiFlowHubError::FlowKindMismatch { .. })
        ));
        assert!(matches!(
            hub.start_flow_run(
                "seed-wf",
                StartRunRequest {
                    flow: Some("other".into()),
                    inputs: Default::default()
                }
            ),
            Err(MultiFlowHubError::InvalidRequest { .. })
        ));
        assert!(matches!(
            hub.find_workflow_hub_for_run("no-such-run"),
            Err(MultiFlowHubError::RunNotFound { .. })
        ));
        assert!(matches!(
            hub.find_chat_hub_for_session("no-such-sess"),
            Err(MultiFlowHubError::SessionNotFound { .. })
        ));
        assert!(hub.observation_buffer_for_run("no-such-run").is_none());
        assert!(hub.subscribe_session_observation("no-such-sess").is_none());

        // Register second workflow -> ambiguous top-level resolve_workflow_for_start(None).
        hub.register_flow(reg_req("wf2", FlowKind::Workflow, &wf2, false))
            .unwrap();
        assert!(matches!(
            hub.resolve_workflow_for_start(None),
            Err(MultiFlowHubError::InvalidRequest { .. })
        ));

        // Register chat flow with explicit chat_db, verify FlowBackend::Chat & session lookup & reload.
        let mut chat_req = reg_req("chat1", FlowKind::Chat, &chat1, false);
        chat_req.chat_db = Some(
            dir.path()
                .join("explicit-chat.sqlite")
                .display()
                .to_string(),
        );
        hub.register_flow(chat_req).unwrap();
        let chat_hub = hub.chat_hub("chat1").unwrap();
        assert_eq!(
            FlowBackend::Chat(Arc::clone(&chat_hub)).kind(),
            FlowKind::Chat
        );
        let sess = chat_hub
            .create_session(mf_protocol::chat::CreateSessionRequest::default())
            .unwrap();
        assert!(hub.find_chat_hub_for_session(&sess.id).is_ok());
        assert!(hub.subscribe_session_observation(&sess.id).is_some());
        assert!(hub.reload_flow("chat1", None, false).is_ok());

        // Replacement with a broken executable rolls back to the previous flow.
        assert!(
            hub.register_flow(reg_req("wf2", FlowKind::Workflow, &bad_exe, true))
                .is_err()
        );
        assert!(hub.get_flow("wf2").is_ok());

        // Replacement with a valid executable succeeds.
        assert!(
            hub.register_flow(reg_req("wf2", FlowKind::Workflow, &wf1, true))
                .is_ok()
        );

        // Blank executable rejected.
        assert!(matches!(
            hub.register_flow(reg_req("wf3", FlowKind::Workflow, Path::new("   "), false)),
            Err(MultiFlowHubError::InvalidRequest { .. })
        ));

        // Compile request validation errors (neither / both / empty definition_path).
        let base_compile = CompileFlowRequest {
            name: "c1".into(),
            kind: FlowKind::Workflow,
            definition_path: None,
            definition: None,
            output: None,
            build_dir: None,
            locked: false,
            telemetry: true,
            mode: None,
            bundle_actors: false,
            arguments: vec![],
            inputs: None,
            inputs_file: None,
            verbose: 0,
            chat_db: None,
            chat_profile: None,
            max_concurrent_runs: None,
            max_active_sessions: None,
            autostart: false,
            restart_policy: None,
            replace: false,
        };
        assert!(matches!(
            hub.compile_and_register_flow(base_compile.clone()),
            Err(MultiFlowHubError::InvalidRequest { .. })
        ));
        let mut both_compile = base_compile.clone();
        both_compile.definition_path = Some("a.json".into());
        both_compile.definition = Some(serde_json::json!({}));
        assert!(matches!(
            hub.compile_and_register_flow(both_compile),
            Err(MultiFlowHubError::InvalidRequest { .. })
        ));
        let mut blank_def_path = base_compile;
        blank_def_path.definition_path = Some("   ".into());
        assert!(matches!(
            hub.compile_and_register_flow(blank_def_path),
            Err(MultiFlowHubError::InvalidRequest { .. })
        ));

        // Reload & unregister error branches + recompile without definition.
        assert!(matches!(
            hub.reload_flow("missing", None, false),
            Err(MultiFlowHubError::FlowNotFound { .. })
        ));
        assert!(matches!(
            hub.reload_flow("seed-wf", None, true),
            Err(MultiFlowHubError::InvalidRequest { .. })
        ));
        assert!(matches!(
            hub.unregister_flow("missing"),
            Err(MultiFlowHubError::FlowNotFound { .. })
        ));

        // In-progress busy guard rejects concurrent mutations on the same flow.
        {
            let _busy = hub.acquire_in_progress("wf2").unwrap();
            assert!(matches!(
                hub.unregister_flow("wf2"),
                Err(MultiFlowHubError::FlowInProgress { .. })
            ));
        }

        // Removing all workflow flows makes resolve_workflow_for_start(None) fail cleanly.
        hub.unregister_flow("seed-wf").unwrap();
        hub.unregister_flow("wf2").unwrap();
        assert!(matches!(
            hub.resolve_workflow_for_start(None),
            Err(MultiFlowHubError::InvalidRequest { .. })
        ));

        // Single-flow wrapper disables dynamic mutations and handles primary_* lookups.
        let single_chat = MultiFlowHub::single_chat(chat_hub);
        assert!(single_chat.primary_workflow_hub().is_none());
        assert!(matches!(
            single_chat.register_flow(reg_req("x", FlowKind::Workflow, &wf1, false)),
            Err(MultiFlowHubError::DynamicFlowsDisabled)
        ));

        // Shutdown marks closed and subsequent operations fail with Closed.
        hub.shutdown();
        hub.shutdown();
        assert!(matches!(
            hub.unregister_flow("chat1"),
            Err(MultiFlowHubError::Closed)
        ));
    }

    #[test]
    fn observation_store_fallback_queries_and_single_workflow_without_store() {
        use crate::server::observation_store::{FinishedObservationRun, StartedObservationRun};
        use mf_protocol::{ObservationTarget, workflow::RunState};

        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let wf = dir.path().join("wf.elf");
        write_workflow_elf(&wf);

        let hub = MultiFlowHub::open(MultiFlowHubConfig {
            state_dir: Some(state_dir.clone()),
            ..Default::default()
        })
        .unwrap();
        hub.register_flow(reg_req("alpha", FlowKind::Workflow, &wf, false))
            .unwrap();

        // Seed a persisted run for a flow that is later unregistered so top-level fallbacks run.
        let store = hub.observation_store.as_ref().unwrap();
        store
            .record_run_started(&StartedObservationRun {
                run_id: "hist-1".into(),
                target: ObservationTarget::Run {
                    run_id: "hist-1".into(),
                },
                flow: Some("retired".into()),
                workflow_id: "wf-1".into(),
                description: serde_json::json!({ "workflow_id": "wf-1" }),
                started_at_ms: 100,
                inputs: vec![],
            })
            .unwrap();
        store
            .record_run_finished(&FinishedObservationRun {
                run_id: "hist-1".into(),
                state: RunState::Succeeded,
                finished_at_ms: 150,
                exit_code: Some(0),
                signal: None,
                stdout: "done".into(),
                stderr: String::new(),
                error: None,
                capture_error: None,
            })
            .unwrap();

        assert_eq!(hub.list_all_runs().len(), 1);
        assert_eq!(hub.get_run("hist-1").unwrap().run_id, "hist-1");
        assert_eq!(hub.get_run_output("hist-1").unwrap().stdout, "done");
        assert!(hub.observation_buffer_for_run("hist-1").is_some());
        let span_filter = SpanQuery {
            limit: 10,
            ..Default::default()
        };
        let log_filter = LogQuery {
            limit: 10,
            ..Default::default()
        };
        assert_eq!(
            hub.query_run_spans("hist-1", None, &span_filter)
                .unwrap()
                .spans
                .len(),
            0
        );
        assert_eq!(
            hub.query_run_logs("hist-1", None, &log_filter)
                .unwrap()
                .logs
                .len(),
            0
        );
        assert!(matches!(
            hub.get_run("missing"),
            Err(MultiFlowHubError::RunNotFound { .. })
        ));
        assert!(matches!(
            hub.get_run_output("missing"),
            Err(MultiFlowHubError::RunNotFound { .. })
        ));
        assert!(matches!(
            hub.query_run_spans("missing", None, &span_filter),
            Err(MultiFlowHubError::RunNotFound { .. })
        ));
        assert!(matches!(
            hub.query_run_logs("missing", None, &log_filter),
            Err(MultiFlowHubError::RunNotFound { .. })
        ));
        assert!(matches!(
            hub.query_run_spans("hist-1", Some("alpha"), &span_filter),
            Err(MultiFlowHubError::RunNotFound { .. })
        ));
        assert!(matches!(
            hub.query_run_logs("hist-1", Some("alpha"), &log_filter),
            Err(MultiFlowHubError::RunNotFound { .. })
        ));
        assert!(matches!(
            hub.query_run_spans("hist-1", Some("missing-flow"), &span_filter),
            Err(MultiFlowHubError::FlowNotFound { .. })
        ));
        assert!(matches!(
            hub.query_run_logs("hist-1", Some("missing-flow"), &log_filter),
            Err(MultiFlowHubError::FlowNotFound { .. })
        ));

        // Single-workflow wrapper without an observation_store still validates run existence cleanly.
        let wf_hub = WorkflowHub::open(WorkflowHubConfig::new(wf, RunOptions::default())).unwrap();
        let single_wf = MultiFlowHub::single_workflow(wf_hub);
        assert!(matches!(
            single_wf.query_run_spans("missing", None, &span_filter),
            Err(MultiFlowHubError::Workflow { .. })
        ));
        assert!(matches!(
            single_wf.query_run_logs("missing", None, &log_filter),
            Err(MultiFlowHubError::Workflow { .. })
        ));
        let flow_name = single_wf.list_flows()[0].name.clone();
        assert!(matches!(
            single_wf.query_run_spans("missing", Some(&flow_name), &span_filter),
            Err(MultiFlowHubError::Workflow { .. })
        ));
        assert!(matches!(
            single_wf.query_run_logs("missing", Some(&flow_name), &log_filter),
            Err(MultiFlowHubError::Workflow { .. })
        ));

        hub.shutdown();
    }

    #[test]
    fn resolve_autostart_policy_validates_kind_and_policy_combinations() {
        assert_eq!(
            resolve_autostart_policy(FlowKind::Workflow, false, None).unwrap(),
            (false, RestartPolicy::Never)
        );
        assert_eq!(
            resolve_autostart_policy(FlowKind::Workflow, false, Some(RestartPolicy::Never))
                .unwrap(),
            (false, RestartPolicy::Never)
        );
        assert_eq!(
            resolve_autostart_policy(FlowKind::Workflow, true, None).unwrap(),
            (true, RestartPolicy::OnFailure)
        );
        assert_eq!(
            resolve_autostart_policy(FlowKind::Workflow, true, Some(RestartPolicy::Never)).unwrap(),
            (true, RestartPolicy::Never)
        );
        assert_eq!(
            resolve_autostart_policy(FlowKind::Workflow, true, Some(RestartPolicy::Always))
                .unwrap(),
            (true, RestartPolicy::Always)
        );
        assert!(matches!(
            resolve_autostart_policy(FlowKind::Workflow, false, Some(RestartPolicy::OnFailure)),
            Err(MultiFlowHubError::InvalidRequest { .. })
        ));
        assert!(matches!(
            resolve_autostart_policy(FlowKind::Workflow, false, Some(RestartPolicy::Always)),
            Err(MultiFlowHubError::InvalidRequest { .. })
        ));
        assert!(matches!(
            resolve_autostart_policy(FlowKind::Chat, true, None),
            Err(MultiFlowHubError::InvalidRequest { .. })
        ));
        assert!(matches!(
            resolve_autostart_policy(FlowKind::Chat, false, Some(RestartPolicy::Never)),
            Err(MultiFlowHubError::InvalidRequest { .. })
        ));
    }

    #[test]
    fn autostart_persisted_skip_cli_failure_and_install_rollback_cover_error_paths() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();

        let non_exec = dir.path().join("non-exec.elf");
        write_workflow_elf(&non_exec);
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o600)).unwrap();

        let chat_elf = dir.path().join("chat.elf");
        write_chat_elf(&chat_elf);

        // Seed flows.json with:
        // 1. invalid autostart chat flow (skipped during open)
        // 2. persisted autostart workflow whose binary is not executable (warns on start_autostart_flows)
        let seeded = serde_json::json!({
            "version": 1,
            "flows": [
                {
                    "name": "bad-chat-autostart",
                    "kind": "chat",
                    "executable": chat_elf,
                    "autostart": true,
                    "restart_policy": "on_failure",
                    "registered_at_ms": 1
                },
                {
                    "name": "persisted-non-exec",
                    "kind": "workflow",
                    "executable": non_exec,
                    "autostart": true,
                    "restart_policy": "on_failure",
                    "registered_at_ms": 2
                }
            ]
        });
        fs::write(
            state_dir.join("flows.json"),
            serde_json::to_vec_pretty(&seeded).unwrap(),
        )
        .unwrap();

        let hub = MultiFlowHub::open(MultiFlowHubConfig {
            state_dir: Some(state_dir.clone()),
            ..Default::default()
        })
        .unwrap();
        // Invalid chat autostart entry was skipped; persisted workflow entry was restored.
        assert_eq!(hub.list_flows().len(), 1);
        assert_eq!(hub.list_flows()[0].name, "persisted-non-exec");
        // Persisted autostart launch failure warns rather than aborting startup.
        hub.start_autostart_flows().unwrap();

        // Registering a new autostart flow whose executable cannot spawn rolls back cleanly.
        let mut bad_reg = reg_req("rollback-new", FlowKind::Workflow, &non_exec, false);
        bad_reg.autostart = true;
        bad_reg.restart_policy = Some(RestartPolicy::OnFailure);
        assert!(hub.register_flow(bad_reg).is_err());
        assert!(matches!(
            hub.get_flow("rollback-new"),
            Err(MultiFlowHubError::FlowNotFound { .. })
        ));

        // Replacing an existing flow with a non-executable autostart flow rolls back to the prior entry.
        let mut bad_replace = reg_req("persisted-non-exec", FlowKind::Workflow, &non_exec, true);
        bad_replace.autostart = true;
        assert!(hub.register_flow(bad_replace).is_err());
        assert!(hub.get_flow("persisted-non-exec").is_ok());

        hub.shutdown();
        drop(hub);

        // CLI-supplied autostart flow with non-executable binary fails start_autostart_flows().
        let cli_hub = MultiFlowHub::open(MultiFlowHubConfig {
            initial_flows: vec![InitialFlowSpec {
                name: "cli-non-exec".into(),
                kind: FlowKind::Workflow,
                executable: non_exec,
                run_options: RunOptions::default(),
                chat_db: None,
                chat_profile: None,
                max_concurrent_runs: None,
                max_active_sessions: None,
                autostart: true,
                restart_policy: RestartPolicy::OnFailure,
            }],
            ..Default::default()
        })
        .unwrap();
        assert!(cli_hub.start_autostart_flows().is_err());
        cli_hub.shutdown();
    }
}
