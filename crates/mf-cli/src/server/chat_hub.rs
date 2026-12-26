//! Multi-client, multi-session Chat Service hub hosted inside `mf-cli`.

use crate::server::{
    actor_hub::ActorHub,
    observation::{DEFAULT_MAX_OBSERVATION_BYTES, ObservationBuffer, unix_ms},
    observation_store::{FinishedObservationRun, ObservationStore, StartedObservationRun},
};
use mf_chat::{
    AgentCallFrame, AgentRunSummary, CallUsage, ChatDatabase, ChatError, ConversationResult,
    Invocation, ModelIdentity, ModelSelection, NextTurnQueue, PendingMessageId, PreviewDelta,
    Session, ToolExecutionMetrics, UncommittedCompletion,
    contract::{CompletionState, ReconciledCompletion, TurnExit},
    display::{self, CompactionStatus, DraftWriter, UserPlacement},
    performance::{CallSummary, FULL_FOOTER_COLUMNS},
};
use mf_protocol::{
    ErrorCode, ErrorReply, GlobalEvent, MAX_INPUT_BYTES, ObservationStream, ObservationTarget,
    PROTOCOL_VERSION, ReloadDisposition, ReloadReply, ServerInfo, ServerMode, WsServerMessage,
    chat::{
        AgentCallFrameDto, AgentRunMessageDto, AgentRunPageReply, AgentRunSummaryDto,
        ChatServerInfo, CompactionStatusDto, CreateSessionRequest, DeleteSessionReply,
        DisplayMessageDto, DisplayPageReply, DisplayRecordDto, DisplayToolDto, InvocationInfo,
        LivePreviewSnapshot, LiveSubAgentRunDto, ModelInfoDto, ModelsListReply, PendingEntry,
        PreviewSegmentDto, QueueInputReply, QueueInputRequest, RecoveryAction, RecoveryRequest,
        RespondToolConfirmationReply, RespondToolConfirmationRequest, RetainedSummary,
        RetryTurnRequest, ReturnedInput, ReturnedInputKind, SelectModelReply, SelectModelRequest,
        SessionEvent, SessionEventEnvelope, SessionInfo, SessionListReply, SessionPhase,
        SessionSnapshot, SteerInputReply, SteerInputRequest, SubmitTurnReply, SubmitTurnRequest,
        ToolCallPreviewDto, ToolConfirmationDto, ToolExecutionDto, TurnFooter,
        UpdateSessionRequest, UserPlacementDto, WithdrawReply, WithdrawRequest,
    },
};
use mf_runtime::StreamCancellation;
use mf_telemetry::identity::RunId;
use mf_tui::{
    chat::{ChatLaunch, ChatOptions, ChatRunError, LivePreview},
    run::RunError,
    runner::{RunnerCompletion, RunnerError, RunnerInvocation},
};
use snafu::{ResultExt, Snafu, ensure};
use std::{
    collections::{BTreeMap, VecDeque},
    os::unix::process::ExitStatusExt,
    path::PathBuf,
    process::ExitStatus,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::sync::broadcast;

const DEFAULT_MAX_ACTIVE_SESSIONS: usize = 4;
const EVENT_RING_LIMIT: usize = 1024;
const SESSION_BROADCAST_CAPACITY: usize = 256;

#[derive(Debug, Snafu)]
pub enum ChatHubError {
    #[snafu(transparent)]
    Domain { source: ChatError },
    #[snafu(transparent)]
    Launch { source: ChatRunError },
    #[snafu(transparent)]
    Inputs {
        source: mf_runtime::WorkflowInputError,
    },
    #[snafu(display("could not serialize chat protocol payload: {source}"))]
    Json { source: serde_json::Error },
    #[snafu(display("{message}"))]
    Invalid { message: String },
    #[snafu(display("session state changed; refresh before retrying"))]
    Stale,
    #[snafu(display("finish, cancel, or recover the active turn first"))]
    Busy,
    #[snafu(display("maximum concurrent active sessions ({limit}) reached"))]
    Capacity { limit: usize },
    #[snafu(display("this session is not accepting queued follow-ups"))]
    NextTurnClosed,
    #[snafu(display("this turn is not accepting steering input"))]
    SteeringClosed,
    #[snafu(display("there is no unsaved reply to recover"))]
    MissingReply,
    #[snafu(display("chat server is closed"))]
    Closed,
}

impl ChatHubError {
    pub fn to_reply(&self) -> (axum::http::StatusCode, ErrorReply) {
        use axum::http::StatusCode;
        let (status, code) = match self {
            Self::Stale => (StatusCode::CONFLICT, ErrorCode::Stale),
            Self::Busy
            | Self::Domain {
                source: ChatError::SessionBusy { .. },
            } => (StatusCode::CONFLICT, ErrorCode::Busy),
            Self::Capacity { .. } => (StatusCode::TOO_MANY_REQUESTS, ErrorCode::CapacityExceeded),
            Self::Closed => (StatusCode::SERVICE_UNAVAILABLE, ErrorCode::Closed),
            Self::Domain {
                source: ChatError::SessionMissing { .. } | ChatError::TurnMissing { .. },
            } => (StatusCode::NOT_FOUND, ErrorCode::NotFound),
            Self::Invalid { .. }
            | Self::NextTurnClosed
            | Self::SteeringClosed
            | Self::MissingReply
            | Self::Inputs { .. }
            | Self::Domain {
                source: ChatError::Invalid { .. } | ChatError::SessionArchived { .. },
            } => (StatusCode::BAD_REQUEST, ErrorCode::BadRequest),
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

pub struct ChatHubConfig {
    pub executable: PathBuf,
    pub options: ChatOptions,
    pub max_active_sessions: usize,
    pub max_observation_bytes: usize,
    pub flow_name: Option<String>,
    pub global_sink: Option<broadcast::Sender<WsServerMessage>>,
    pub observation_store: Option<Arc<ObservationStore>>,
    pub actor_hub: Option<Arc<ActorHub>>,
}

impl ChatHubConfig {
    pub fn new(executable: PathBuf, options: ChatOptions) -> Self {
        Self {
            executable,
            options,
            max_active_sessions: DEFAULT_MAX_ACTIVE_SESSIONS,
            max_observation_bytes: DEFAULT_MAX_OBSERVATION_BYTES,
            flow_name: None,
            global_sink: None,
            observation_store: None,
            actor_hub: None,
        }
    }
}

struct ChatRuntime {
    launch: Arc<ChatLaunch>,
    description_json: serde_json::Value,
    workflow_name: String,
    active_model: Option<String>,
    active_context_window: Option<u64>,
    loading_default_model: bool,
}

#[derive(Clone, Debug)]
enum QueuedKind {
    Prompt(String),
    Reload,
}

#[derive(Clone, Debug)]
struct QueuedEntry {
    wire_id: u64,
    client_id: Option<String>,
    kind: QueuedKind,
}

impl AsRef<str> for QueuedEntry {
    fn as_ref(&self) -> &str {
        match &self.kind {
            QueuedKind::Prompt(text) => text,
            QueuedKind::Reload => "/reload",
        }
    }
}

struct SteeringEntry {
    wire_id: u64,
    pending_id: PendingMessageId,
    client_id: Option<String>,
    text: String,
}

struct CapturedTurn {
    status: ExitStatus,
    reason: TurnExit,
    stderr: String,
    capture_error: Option<String>,
    reply: Option<ConversationResult>,
}

enum RetainedInner {
    Ready(UncommittedCompletion),
    Exited(CapturedTurn),
}

struct RetainedState {
    invocation: Invocation,
    inner: RetainedInner,
    summary: RetainedSummary,
}

/// Server-side in-memory accumulator mirroring live preview segments for attach/reconnect snapshots.
#[derive(Default)]
struct ServerPreviewState {
    invocation: Option<Invocation>,
    segments: Vec<PreviewSegmentDto>,
    subagents: LivePreview,
    warning: Option<String>,
    incomplete: bool,
    revision: u64,
}

impl ServerPreviewState {
    fn begin(&mut self, invocation: Invocation) {
        self.invocation = Some(invocation);
        self.segments.clear();
        self.subagents = LivePreview::default();
        self.warning = None;
        self.incomplete = false;
        self.revision = self.revision.saturating_add(1);
    }

    fn apply_delta(&mut self, delta: &PreviewDelta) {
        self.revision = self.revision.saturating_add(1);
        match delta {
            PreviewDelta::Text { delta } => {
                if let Some(existing) = self
                    .segments
                    .iter_mut()
                    .rev()
                    .find(|s| s.model_call_id == delta.model_call_id && s.tool.is_none())
                {
                    existing.text.push_str(&delta.text);
                } else {
                    self.segments.push(PreviewSegmentDto {
                        model_call_id: delta.model_call_id.clone(),
                        tool: None,
                        text: delta.text.clone(),
                    });
                }
            }
            PreviewDelta::ToolCall { delta } => {
                if let Some(existing) = self.segments.iter_mut().rev().find(|s| {
                    s.model_call_id == delta.model_call_id
                        && s.tool
                            .as_ref()
                            .is_some_and(|t| !t.output && t.index == delta.index)
                }) {
                    if let Some(tool) = &mut existing.tool {
                        if delta.id.is_some() {
                            tool.id.clone_from(&delta.id);
                        }
                        if delta.name.is_some() {
                            tool.name.clone_from(&delta.name);
                        }
                    }
                    existing.text.push_str(&delta.arguments);
                } else {
                    self.segments.push(PreviewSegmentDto {
                        model_call_id: delta.model_call_id.clone(),
                        tool: Some(ToolCallPreviewDto {
                            index: delta.index,
                            id: delta.id.clone(),
                            name: delta.name.clone(),
                            output: false,
                        }),
                        text: delta.arguments.clone(),
                    });
                }
            }
            PreviewDelta::ToolOutput { delta } => {
                if let Some(existing) = self.segments.iter_mut().rev().find(|s| {
                    s.model_call_id == delta.context.model_call_id
                        && s.tool.as_ref().is_some_and(|t| {
                            t.output && t.id.as_deref() == Some(delta.context.tool_call_id.as_str())
                        })
                }) {
                    existing.text.clone_from(&delta.value);
                } else {
                    self.segments.push(PreviewSegmentDto {
                        model_call_id: delta.context.model_call_id.clone(),
                        tool: Some(ToolCallPreviewDto {
                            index: 0,
                            id: Some(delta.context.tool_call_id.clone()),
                            name: Some(delta.context.name.clone()),
                            output: true,
                        }),
                        text: delta.value.clone(),
                    });
                }
            }
            PreviewDelta::SubAgent { delta } => {
                let _ = self.subagents.apply_subagent(delta);
            }
        }
    }

    fn snapshot(&self) -> LivePreviewSnapshot {
        LivePreviewSnapshot {
            invocation: self.invocation.as_ref().map(invocation_dto),
            segments: self.segments.clone(),
            subagents: self
                .subagents
                .subagent_order
                .iter()
                .filter_map(|key| self.subagents.subagents.get(key))
                .map(live_subagent_dto)
                .collect(),
            warning: self.warning.clone(),
            incomplete: self.incomplete,
            revision: self.revision,
        }
    }
}

struct SessionRuntimeState {
    flow: Option<String>,
    revision: u64,
    event_seq: u64,
    history_version: u64,
    phase: SessionPhase,
    active_invocation: Option<Invocation>,
    active_prompt: Option<String>,
    active_placement: Option<UserPlacementDto>,
    started_at: Option<Instant>,
    elapsed_ms: Option<u64>,
    compacting: bool,
    detail: Option<String>,
    preview: ServerPreviewState,
    retained: Option<RetainedState>,
    next_turns: Option<NextTurnQueue<QueuedEntry>>,
    steering: Option<mf_chat::SteeringInbox>,
    steering_entries: Vec<SteeringEntry>,
    confirmation: Option<mf_chat::ToolConfirmationInbox>,
    returned: VecDeque<ReturnedInput>,
    observation: Option<ObservationBuffer>,
    tool_executions: BTreeMap<String, ToolExecutionDto>,
    cancel: Arc<AtomicBool>,
    events_ring: VecDeque<SessionEventEnvelope>,
    running: bool,
}

impl Default for SessionRuntimeState {
    fn default() -> Self {
        Self {
            flow: None,
            revision: 1,
            event_seq: 0,
            history_version: 1,
            phase: SessionPhase::Ready,
            active_invocation: None,
            active_prompt: None,
            active_placement: None,
            started_at: None,
            elapsed_ms: None,
            compacting: false,
            detail: None,
            preview: ServerPreviewState::default(),
            retained: None,
            next_turns: None,
            steering: None,
            steering_entries: Vec::new(),
            confirmation: None,
            returned: VecDeque::new(),
            observation: None,
            tool_executions: BTreeMap::new(),
            cancel: Arc::new(AtomicBool::new(false)),
            events_ring: VecDeque::new(),
            running: false,
        }
    }
}

impl SessionRuntimeState {
    fn pending_followups(&self) -> Vec<PendingEntry> {
        self.next_turns.as_ref().map_or_else(Vec::new, |q| {
            q.pending()
                .map(|(_, entry)| PendingEntry {
                    id: entry.wire_id,
                    text: entry.as_ref().to_owned(),
                    preview: summarize_line(entry.as_ref()),
                    is_reload: matches!(entry.kind, QueuedKind::Reload),
                })
                .collect()
        })
    }

    fn pending_steering(&self) -> Vec<PendingEntry> {
        let Some(inbox) = &self.steering else {
            return Vec::new();
        };
        let live = inbox.pending();
        live.into_iter()
            .map(|(pid, text)| {
                let text = text.to_string();
                let wire_id = self
                    .steering_entries
                    .iter()
                    .find(|e| e.pending_id == pid)
                    .map_or(0, |e| e.wire_id);
                PendingEntry {
                    id: wire_id,
                    preview: summarize_line(&text),
                    text,
                    is_reload: false,
                }
            })
            .collect()
    }

    fn pending_confirmations(&self) -> Vec<ToolConfirmationDto> {
        self.confirmation.as_ref().map_or_else(Vec::new, |inbox| {
            inbox
                .pending()
                .into_iter()
                .map(|req| ToolConfirmationDto {
                    id: req.id,
                    invocation: invocation_dto(&req.invocation),
                    tool_call_id: req.tool_call_id,
                    tool_name: req.tool_name,
                    arguments: req.arguments,
                    decision: req.decision,
                    risk_level: req.risk_level,
                    user_authorization: req.user_authorization,
                    rationale: req.rationale,
                })
                .collect()
        })
    }

    fn push_event(
        &mut self,
        session_id: &str,
        bump_revision: bool,
        event: SessionEvent,
        tx: &broadcast::Sender<SessionEventEnvelope>,
    ) {
        if bump_revision {
            self.revision = self.revision.saturating_add(1);
        }
        self.event_seq = self.event_seq.saturating_add(1);
        let envelope = SessionEventEnvelope {
            session_id: session_id.to_owned(),
            seq: self.event_seq,
            revision: self.revision,
            event,
        };
        if self.events_ring.len() >= EVENT_RING_LIMIT {
            self.events_ring.pop_front();
        }
        self.events_ring.push_back(envelope.clone());
        let _ = tx.send(envelope);
    }

    fn snapshot(&self, session: Session, context_tokens: Option<u64>) -> SessionSnapshot {
        let can_steer = self.phase == SessionPhase::Running && self.steering.is_some();
        SessionSnapshot {
            session: session_dto(session),
            flow: self.flow.clone(),
            revision: self.revision,
            event_seq: self.event_seq,
            history_version: self.history_version,
            phase: self.phase,
            active_invocation: self.active_invocation.as_ref().map(invocation_dto),
            active_prompt: self.active_prompt.clone(),
            active_placement: self.active_placement,
            elapsed_ms: self
                .started_at
                .map(|s| s.elapsed().as_millis() as u64)
                .or(self.elapsed_ms),
            compacting: self.compacting,
            can_steer,
            context_tokens,
            detail: self.detail.clone(),
            preview: self.preview.snapshot(),
            retained: self.retained.as_ref().map(|r| r.summary.clone()),
            followups: self.pending_followups(),
            steering: self.pending_steering(),
            returned: self.returned.iter().cloned().collect(),
            observation: self.observation.as_ref().map(ObservationBuffer::info),
            tool_executions: self.tool_executions.clone(),
            pending_confirmations: self.pending_confirmations(),
        }
    }
}

struct SessionSlot {
    session_id: String,
    state: Mutex<SessionRuntimeState>,
    tx: broadcast::Sender<SessionEventEnvelope>,
    obs_tx: broadcast::Sender<ObservationBuffer>,
}

impl SessionSlot {
    fn new(session_id: String, flow: Option<String>) -> Self {
        let (tx, _) = broadcast::channel(SESSION_BROADCAST_CAPACITY);
        let (obs_tx, _) = broadcast::channel(16);
        Self {
            session_id,
            state: Mutex::new(SessionRuntimeState {
                flow,
                ..SessionRuntimeState::default()
            }),
            tx,
            obs_tx,
        }
    }
}

pub enum SessionSubscribeResult {
    Snapshot(Box<SessionSnapshot>),
    Events(Vec<SessionEventEnvelope>),
}

pub struct ChatHub {
    config: ChatHubConfig,
    database: Arc<ChatDatabase>,
    model_selection: Arc<Mutex<ModelSelection>>,
    runtime: RwLock<ChatRuntime>,
    sessions: Mutex<BTreeMap<String, Arc<SessionSlot>>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
    global_tx: broadcast::Sender<WsServerMessage>,
    next_id: AtomicU64,
    closed: Arc<AtomicBool>,
}

impl ChatHub {
    pub fn open(config: ChatHubConfig) -> Result<Arc<Self>, ChatHubError> {
        let launch = ChatLaunch::prepare(&config.executable, config.options.clone())?;
        let (database, model_selection) = launch.open_database()?;
        let loading_default_model = model_selection.needs_default_model();
        let active_model = if loading_default_model {
            None
        } else {
            model_selection.display_model()
        };
        let active_context_window = active_model
            .as_deref()
            .and_then(|m| model_selection.cached_context_window(m).flatten());
        let description_json =
            serde_json::to_value(launch.runner.description()).context(JsonSnafu)?;
        let workflow_name = config
            .executable
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let (global_tx, _) = broadcast::channel(64);
        let hub = Arc::new(Self {
            config,
            database: Arc::new(database),
            model_selection: Arc::new(Mutex::new(model_selection)),
            runtime: RwLock::new(ChatRuntime {
                launch: Arc::new(launch),
                description_json,
                workflow_name,
                active_model,
                active_context_window,
                loading_default_model,
            }),
            sessions: Mutex::new(BTreeMap::new()),
            workers: Mutex::new(Vec::new()),
            global_tx,
            next_id: AtomicU64::new(1),
            closed: Arc::new(AtomicBool::new(false)),
        });

        // Probe default model or context window asynchronously without blocking server startup.
        let bg = Arc::clone(&hub);
        if let Ok(handle) = thread::Builder::new()
            .name("mf-chat-model-probe".into())
            .spawn(move || bg.run_startup_model_probe())
        {
            hub.workers.lock().unwrap().push(handle);
        }

        Ok(hub)
    }

    fn run_startup_model_probe(&self) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let needs_default = self.model_selection.lock().unwrap().needs_default_model();
        if needs_default {
            let update = self
                .model_selection
                .lock()
                .unwrap()
                .discover_default_model();
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            {
                let mut rt = self.runtime.write().unwrap();
                rt.loading_default_model = false;
                rt.active_model.clone_from(&update.model);
                rt.active_context_window = update.context_window;
            }
            self.emit_global(WsServerMessage::GlobalEvent {
                event: GlobalEvent::ModelSelected {
                    flow: self.config.flow_name.clone(),
                    model: update.model,
                    context_window: update.context_window,
                    automatic: true,
                    warning: update.warning,
                },
            });
        } else {
            let model = self.model_selection.lock().unwrap().display_model();
            if let Some(model) = model {
                let window = self
                    .model_selection
                    .lock()
                    .unwrap()
                    .probe_context_window(&model);
                if let Some(window) = window
                    && !self.closed.load(Ordering::Acquire)
                {
                    {
                        let mut rt = self.runtime.write().unwrap();
                        if rt.active_model.as_deref() == Some(model.as_str()) {
                            rt.active_context_window = Some(window);
                        }
                    }
                    self.emit_global(WsServerMessage::GlobalEvent {
                        event: GlobalEvent::ContextWindowUpdated {
                            flow: self.config.flow_name.clone(),
                            model,
                            context_window: Some(window),
                        },
                    });
                }
            }
        }
    }

    fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn executable(&self) -> &std::path::Path {
        &self.config.executable
    }

    pub fn database(&self) -> &Arc<ChatDatabase> {
        &self.database
    }

    pub fn subscribe_global(&self) -> broadcast::Receiver<WsServerMessage> {
        self.global_tx.subscribe()
    }

    pub fn emit_global(&self, message: WsServerMessage) {
        if let Some(sink) = &self.config.global_sink {
            let _ = sink.send(message.clone());
        }
        let _ = self.global_tx.send(message);
    }

    pub fn server_info(&self) -> ServerInfo {
        let supports_model_selection = self
            .model_selection
            .lock()
            .unwrap()
            .supports_model_selection();
        let rt = self.runtime.read().unwrap();
        ServerInfo {
            protocol_version: PROTOCOL_VERSION,
            mode: ServerMode::Chat,
            workflow_name: rt.workflow_name.clone(),
            workflow_id: rt.launch.runner.description().workflow_id.to_string(),
            description: rt.description_json.clone(),
            workflow: None,
            chat: Some(ChatServerInfo {
                profile: self.config.options.profile.clone(),
                supports_steering: rt.launch.contract.supports_steering,
                supports_tool_confirmation: rt.launch.contract.supports_tool_confirmation,
                supports_model_selection,
                active_model: rt.active_model.clone(),
                active_context_window: rt.active_context_window,
                loading_default_model: rt.loading_default_model,
            }),
            flows: None,
        }
    }

    fn slot_for(&self, session_id: &str) -> Arc<SessionSlot> {
        let mut sessions = self.sessions.lock().unwrap();
        Arc::clone(sessions.entry(session_id.to_owned()).or_insert_with(|| {
            Arc::new(SessionSlot::new(
                session_id.to_owned(),
                self.config.flow_name.clone(),
            ))
        }))
    }

    pub fn list_sessions(
        &self,
        archived: bool,
        limit: usize,
        after: Option<String>,
    ) -> Result<SessionListReply, ChatHubError> {
        let page = self
            .database
            .list_sessions(archived, limit.clamp(1, 200), after)?;
        Ok(SessionListReply {
            sessions: page.sessions.into_iter().map(session_dto).collect(),
            next_after: page.next_after,
        })
    }

    pub fn create_session(
        &self,
        request: CreateSessionRequest,
    ) -> Result<SessionInfo, ChatHubError> {
        let profile = &self.config.options.profile;
        let session = if let Some(prompt) = request.prompt_title {
            let max_chars = request.max_title_chars.unwrap_or(48).clamp(8, 120);
            self.database
                .create_session_from_prompt(profile, &prompt, max_chars)?
        } else {
            self.database
                .create_session(profile, request.system, request.title)?
        };
        Ok(session_dto(session))
    }

    pub fn update_session(
        &self,
        session_id: &str,
        request: UpdateSessionRequest,
    ) -> Result<SessionInfo, ChatHubError> {
        if let Some(title) = request.title {
            self.database.rename_session(session_id, &title)?;
        }
        if let Some(archived) = request.archived {
            if archived {
                self.database.archive_session(session_id)?;
            } else {
                self.database.restore_session(session_id)?;
            }
        }
        let updated = self.database.session(session_id)?;
        let dto = session_dto(updated);
        let slot = self.slot_for(session_id);
        let mut state = slot.state.lock().unwrap();
        state.push_event(
            session_id,
            true,
            SessionEvent::SessionUpdated {
                session: dto.clone(),
            },
            &slot.tx,
        );
        Ok(dto)
    }

    pub fn delete_session(&self, session_id: &str) -> Result<DeleteSessionReply, ChatHubError> {
        ensure!(!self.closed.load(Ordering::Acquire), ClosedSnafu);
        let slot = self.slot_for(session_id);
        let deleted = {
            let state = slot.state.lock().unwrap();
            ensure!(!state.running && state.retained.is_none(), BusySnafu);
            self.database.delete_session(session_id)?
        };
        {
            let mut sessions = self.sessions.lock().unwrap();
            if let Some(existing) = sessions.get(session_id)
                && Arc::ptr_eq(existing, &slot)
            {
                let state = slot.state.lock().unwrap();
                if !state.running && state.retained.is_none() {
                    drop(state);
                    sessions.remove(session_id);
                }
            }
        }
        self.emit_global(WsServerMessage::GlobalEvent {
            event: GlobalEvent::SessionDeleted {
                id: session_id.to_owned(),
                flow: self.config.flow_name.clone(),
            },
        });
        Ok(DeleteSessionReply {
            id: session_id.to_owned(),
            removed: true,
            title: Some(deleted.title),
        })
    }

    pub fn session_state(&self, session_id: &str) -> Result<SessionSnapshot, ChatHubError> {
        let session = self.database.session(session_id)?;
        let context_tokens = self.database.context_tokens(session_id)?;
        let slot = self.slot_for(session_id);
        let mut state = slot.state.lock().unwrap();
        if !state.running && state.retained.is_none() && state.phase == SessionPhase::Ready {
            // Hydrate latest turn status for freshly opened historical sessions.
            if session.next_sequence > 0
                && let Ok(tail) =
                    self.database
                        .display_page(&session.id, 1, Some(session.next_sequence - 2))
                && let Some(row) = tail.messages.first()
                && let Ok(turn) = self.database.turn(&row.turn_id)
            {
                state.elapsed_ms = stored_elapsed(&turn);
                state.phase = match turn.state.as_str() {
                    "succeeded" => SessionPhase::Succeeded,
                    "cancelled" | "interrupted" => SessionPhase::Cancelled,
                    "failed" => SessionPhase::Failed,
                    _ => SessionPhase::Ready,
                };
                state.detail = turn.error;
            }
        }
        Ok(state.snapshot(session, context_tokens))
    }

    pub fn display_page(
        &self,
        session_id: &str,
        start: i64,
        end: i64,
    ) -> Result<DisplayPageReply, ChatHubError> {
        let session = self.database.session(session_id)?;
        let clamped_start = start.clamp(0, session.next_sequence);
        let clamped_end = end.clamp(clamped_start, session.next_sequence);
        let page = self
            .database
            .display_range(session_id, clamped_start..clamped_end)?;
        let context_tokens = self.database.context_tokens(session_id)?;

        let mut records = Vec::with_capacity(page.messages.len());
        for turn in page.turns() {
            let last = turn.records.len().saturating_sub(1);
            for (idx, record) in turn.records.iter().enumerate() {
                let footer = if turn.ends_turn && idx == last {
                    turn.usages.and_then(turn_footer)
                } else {
                    None
                };
                records.push(display_record_dto(record, footer)?);
            }
        }

        Ok(DisplayPageReply {
            range_start: page.range.start,
            range_end: page.range.end,
            next_sequence: session.next_sequence,
            context_tokens,
            messages: records,
        })
    }

    pub fn agent_run_page(
        &self,
        run_id: &str,
        start: i64,
        end: i64,
    ) -> Result<AgentRunPageReply, ChatHubError> {
        let clamped_start = start.max(0);
        let clamped_end = end
            .max(clamped_start)
            .min(clamped_start.saturating_add(1000));
        let page = self
            .database
            .agent_run_page(run_id, clamped_start..clamped_end)?;
        let messages = page
            .messages
            .iter()
            .map(|m| {
                Ok(AgentRunMessageDto {
                    id: m.id.to_string(),
                    run_id: m.run_id.clone(),
                    sequence: m.sequence,
                    message: display_message_dto(&m.message)?,
                })
            })
            .collect::<Result<Vec<_>, ChatHubError>>()?;
        let unfinished = page
            .unfinished
            .iter()
            .map(|draft| {
                let text = draft.text.load()?;
                let tool = if let Some(output) = &draft.output {
                    Some(ToolCallPreviewDto {
                        index: 0,
                        id: Some(output.tool_call_id.clone()),
                        name: Some(output.name.clone()),
                        output: true,
                    })
                } else {
                    draft.tool.as_ref().map(|t| ToolCallPreviewDto {
                        index: t.index,
                        id: t.id.clone(),
                        name: t.name.clone(),
                        output: false,
                    })
                };
                Ok(PreviewSegmentDto {
                    model_call_id: draft.model_call_id.clone(),
                    tool,
                    text,
                })
            })
            .collect::<Result<Vec<_>, ChatHubError>>()?;
        let usages = page
            .usages
            .into_iter()
            .map(|u| serde_json::to_value(u).context(JsonSnafu))
            .collect::<Result<Vec<_>, ChatHubError>>()?;
        Ok(AgentRunPageReply {
            run: agent_run_summary_dto(&page.run),
            range_start: page.range.start,
            range_end: page.range.end,
            messages,
            unfinished,
            usages,
            children: page.children.iter().map(agent_run_summary_dto).collect(),
        })
    }

    pub fn list_models(&self) -> Result<ModelsListReply, ChatHubError> {
        let models = self.model_selection.lock().unwrap().list_models()?;
        Ok(ModelsListReply {
            models: models
                .into_iter()
                .map(|m| ModelInfoDto {
                    id: m.id,
                    context_window: m.context_window,
                    owned_by: m.owned_by,
                })
                .collect(),
        })
    }

    pub fn select_model(
        self: &Arc<Self>,
        request: SelectModelRequest,
    ) -> Result<SelectModelReply, ChatHubError> {
        let (needs_probe, update) = {
            let mut ms = self.model_selection.lock().unwrap();
            let needs_probe = ms.cached_context_window(&request.model).is_none();
            let update = ms.select_model(&request.model)?;
            (needs_probe, update)
        };
        {
            let mut rt = self.runtime.write().unwrap();
            rt.loading_default_model = false;
            rt.active_model.clone_from(&update.model);
            rt.active_context_window = update.context_window;
        }
        self.emit_global(WsServerMessage::GlobalEvent {
            event: GlobalEvent::ModelSelected {
                flow: self.config.flow_name.clone(),
                model: update.model.clone(),
                context_window: update.context_window,
                automatic: false,
                warning: update.warning.clone(),
            },
        });
        if needs_probe {
            let hub = Arc::clone(self);
            let model = request.model;
            if let Ok(handle) = thread::Builder::new()
                .name("mf-chat-window-probe".into())
                .spawn(move || {
                    let window = hub
                        .model_selection
                        .lock()
                        .unwrap()
                        .probe_context_window(&model);
                    if let Some(window) = window
                        && !hub.closed.load(Ordering::Acquire)
                    {
                        {
                            let mut rt = hub.runtime.write().unwrap();
                            if rt.active_model.as_deref() == Some(model.as_str()) {
                                rt.active_context_window = Some(window);
                            }
                        }
                        hub.emit_global(WsServerMessage::GlobalEvent {
                            event: GlobalEvent::ContextWindowUpdated {
                                flow: hub.config.flow_name.clone(),
                                model,
                                context_window: Some(window),
                            },
                        });
                    }
                })
            {
                self.workers.lock().unwrap().push(handle);
            }
        }
        Ok(SelectModelReply {
            model: update.model,
            context_window: update.context_window,
            warning: update.warning,
        })
    }

    pub fn submit_turn(
        self: &Arc<Self>,
        session_id: &str,
        request: SubmitTurnRequest,
    ) -> Result<SubmitTurnReply, ChatHubError> {
        validate_input(&request.prompt)?;
        ensure!(!self.closed.load(Ordering::Acquire), ClosedSnafu);
        let session = self.database.session(session_id)?;
        ensure!(
            !session.archived,
            InvalidSnafu {
                message: "cannot send messages to an archived session",
            }
        );

        let slot = self.slot_for(session_id);
        let mut state = slot.state.lock().unwrap();
        if let Some(expected) = request.expected_revision {
            ensure!(state.revision == expected, StaleSnafu);
        }
        ensure!(state.retained.is_none(), BusySnafu);

        if state.running {
            ensure!(request.queue_if_busy, BusySnafu);
            ensure!(!state.cancel.load(Ordering::Acquire), NextTurnClosedSnafu);
            let wire_id = self.alloc_id();
            let queue = state
                .next_turns
                .as_mut()
                .ok_or(ChatHubError::NextTurnClosed)?;
            queue.enqueue(QueuedEntry {
                wire_id,
                client_id: request.client_id,
                kind: QueuedKind::Prompt(request.prompt),
            })?;
            let followups = state.pending_followups();
            let steering = state.pending_steering();
            state.push_event(
                session_id,
                true,
                SessionEvent::QueueUpdated {
                    followups,
                    steering,
                },
                &slot.tx,
            );
            let snapshot = state.snapshot(session, self.database.context_tokens(session_id)?);
            return Ok(SubmitTurnReply::Queued {
                id: wire_id,
                snapshot: Box::new(snapshot),
            });
        }

        // Enforce active session concurrency limit.
        let active_sessions = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .filter(|s| !Arc::ptr_eq(s, &slot) && s.state.lock().unwrap().running)
            .count();
        ensure!(
            active_sessions < self.config.max_active_sessions,
            CapacitySnafu {
                limit: self.config.max_active_sessions,
            }
        );

        let invocation = Invocation::new(session_id);
        state.running = true;
        state.phase = SessionPhase::Running;
        state.active_invocation = Some(invocation.clone());
        state.active_prompt = Some(request.prompt.clone());
        state.active_placement = Some(UserPlacementDto::Prompt);
        state.started_at = Some(Instant::now());
        state.elapsed_ms = None;
        state.compacting = false;
        state.detail = None;
        state.tool_executions.clear();
        state.preview.begin(invocation.clone());
        state.cancel.store(false, Ordering::Release);
        state.next_turns = Some(NextTurnQueue::new(invocation.clone()));
        state.revision = state.revision.saturating_add(1);
        state.history_version = state.history_version.saturating_add(1);

        let snapshot = state.snapshot(session.clone(), self.database.context_tokens(session_id)?);
        drop(state);

        self.spawn_session_worker(
            Arc::clone(&slot),
            session,
            invocation.clone(),
            request.prompt,
            None,
        );

        Ok(SubmitTurnReply::Started {
            invocation: invocation_dto(&invocation),
            snapshot: Box::new(snapshot),
        })
    }

    pub fn retry_turn(
        self: &Arc<Self>,
        session_id: &str,
        request: RetryTurnRequest,
    ) -> Result<SubmitTurnReply, ChatHubError> {
        ensure!(!self.closed.load(Ordering::Acquire), ClosedSnafu);
        let session = self.database.session(session_id)?;
        let turn_id = if let Some(id) = request.turn_id {
            id
        } else {
            // Find the latest turn in this session.
            ensure!(
                session.next_sequence > 0,
                InvalidSnafu {
                    message: "no turn available to retry",
                }
            );
            let tail =
                self.database
                    .display_page(session_id, 1, Some(session.next_sequence - 2))?;
            tail.messages
                .first()
                .map(|m| m.turn_id.clone())
                .ok_or_else(|| {
                    InvalidSnafu {
                        message: "no turn available to retry",
                    }
                    .build()
                })?
        };
        let (turn, prompt) = self.database.retry_prompt(&turn_id)?;
        ensure!(
            turn.session_id == session_id,
            InvalidSnafu {
                message: "turn does not belong to this session",
            }
        );

        let slot = self.slot_for(session_id);
        let mut state = slot.state.lock().unwrap();
        if let Some(expected) = request.expected_revision {
            ensure!(state.revision == expected, StaleSnafu);
        }
        ensure!(!state.running && state.retained.is_none(), BusySnafu);

        let invocation = Invocation::new(session_id);
        state.running = true;
        state.phase = SessionPhase::Running;
        state.active_invocation = Some(invocation.clone());
        state.active_prompt = Some(prompt.clone());
        state.active_placement = Some(UserPlacementDto::Prompt);
        state.started_at = Some(Instant::now());
        state.elapsed_ms = None;
        state.compacting = false;
        state.detail = None;
        state.tool_executions.clear();
        state.preview.begin(invocation.clone());
        state.cancel.store(false, Ordering::Release);
        state.next_turns = Some(NextTurnQueue::new(invocation.clone()));
        state.revision = state.revision.saturating_add(1);
        state.history_version = state.history_version.saturating_add(1);
        let snapshot = state.snapshot(session.clone(), self.database.context_tokens(session_id)?);
        drop(state);

        self.spawn_session_worker(
            Arc::clone(&slot),
            session,
            invocation.clone(),
            prompt,
            Some(turn_id),
        );

        Ok(SubmitTurnReply::Started {
            invocation: invocation_dto(&invocation),
            snapshot: Box::new(snapshot),
        })
    }

    pub fn queue_input(
        &self,
        session_id: &str,
        request: QueueInputRequest,
    ) -> Result<QueueInputReply, ChatHubError> {
        validate_input(&request.text)?;
        ensure!(!self.closed.load(Ordering::Acquire), ClosedSnafu);
        let session = self.database.session(session_id)?;
        let slot = self.slot_for(session_id);
        let mut state = slot.state.lock().unwrap();
        if let Some(expected) = request.expected_revision {
            ensure!(state.revision == expected, StaleSnafu);
        }
        ensure!(
            state.running && !state.cancel.load(Ordering::Acquire),
            NextTurnClosedSnafu
        );
        let wire_id = self.alloc_id();
        let queue = state
            .next_turns
            .as_mut()
            .ok_or(ChatHubError::NextTurnClosed)?;
        queue.enqueue(QueuedEntry {
            wire_id,
            client_id: request.client_id,
            kind: QueuedKind::Prompt(request.text),
        })?;
        let followups = state.pending_followups();
        let steering = state.pending_steering();
        state.push_event(
            session_id,
            true,
            SessionEvent::QueueUpdated {
                followups,
                steering,
            },
            &slot.tx,
        );
        let snapshot = state.snapshot(session, self.database.context_tokens(session_id)?);
        Ok(QueueInputReply {
            id: wire_id,
            snapshot: Box::new(snapshot),
        })
    }

    pub fn withdraw_queue(
        &self,
        session_id: &str,
        request: WithdrawRequest,
    ) -> Result<WithdrawReply, ChatHubError> {
        let session = self.database.session(session_id)?;
        let slot = self.slot_for(session_id);
        let mut state = slot.state.lock().unwrap();
        let withdrawn = if let Some(queue) = state.next_turns.as_mut() {
            if let Some(target_wire_id) = request.id {
                let target_pid = queue
                    .pending()
                    .find(|(_, entry)| entry.wire_id == target_wire_id)
                    .map(|(pid, _)| *pid);
                target_pid.and_then(|pid| queue.withdraw(pid))
            } else {
                queue.withdraw_last()
            }
        } else {
            None
        };
        let text = withdrawn.map(|entry| entry.as_ref().to_owned());
        if text.is_some() {
            let followups = state.pending_followups();
            let steering = state.pending_steering();
            state.push_event(
                session_id,
                true,
                SessionEvent::QueueUpdated {
                    followups,
                    steering,
                },
                &slot.tx,
            );
        }
        let snapshot = state.snapshot(session, self.database.context_tokens(session_id)?);
        Ok(WithdrawReply {
            text,
            snapshot: Box::new(snapshot),
        })
    }

    pub fn steer_input(
        &self,
        session_id: &str,
        request: SteerInputRequest,
    ) -> Result<SteerInputReply, ChatHubError> {
        validate_input(&request.text)?;
        ensure!(!self.closed.load(Ordering::Acquire), ClosedSnafu);
        let session = self.database.session(session_id)?;
        let slot = self.slot_for(session_id);
        let mut state = slot.state.lock().unwrap();
        if let Some(expected) = request.expected_revision {
            ensure!(state.revision == expected, StaleSnafu);
        }
        ensure!(
            state.running && !state.cancel.load(Ordering::Acquire),
            SteeringClosedSnafu
        );
        let inbox = state.steering.clone().ok_or(ChatHubError::SteeringClosed)?;
        let pending_id = inbox.submit(request.text.clone())?;
        let wire_id = self.alloc_id();
        state.steering_entries.push(SteeringEntry {
            wire_id,
            pending_id,
            client_id: request.client_id,
            text: request.text,
        });
        let followups = state.pending_followups();
        let steering = state.pending_steering();
        state.push_event(
            session_id,
            true,
            SessionEvent::QueueUpdated {
                followups,
                steering,
            },
            &slot.tx,
        );
        let snapshot = state.snapshot(session, self.database.context_tokens(session_id)?);
        Ok(SteerInputReply {
            id: wire_id,
            snapshot: Box::new(snapshot),
        })
    }

    pub fn withdraw_steer(
        &self,
        session_id: &str,
        request: WithdrawRequest,
    ) -> Result<WithdrawReply, ChatHubError> {
        let session = self.database.session(session_id)?;
        let slot = self.slot_for(session_id);
        let mut state = slot.state.lock().unwrap();
        let text = if let Some(inbox) = state.steering.clone() {
            if let Some(target_wire_id) = request.id {
                let target_pid = state
                    .steering_entries
                    .iter()
                    .find(|e| e.wire_id == target_wire_id)
                    .map(|e| e.pending_id);
                let out = target_pid.and_then(|pid| inbox.withdraw(pid));
                if out.is_some() {
                    state
                        .steering_entries
                        .retain(|e| e.wire_id != target_wire_id);
                }
                out
            } else {
                let out = inbox.withdraw_last();
                if out.is_some() {
                    state.steering_entries.pop();
                }
                out
            }
        } else {
            None
        };
        if text.is_some() {
            let followups = state.pending_followups();
            let steering = state.pending_steering();
            state.push_event(
                session_id,
                true,
                SessionEvent::QueueUpdated {
                    followups,
                    steering,
                },
                &slot.tx,
            );
        }
        let snapshot = state.snapshot(session, self.database.context_tokens(session_id)?);
        Ok(WithdrawReply {
            text,
            snapshot: Box::new(snapshot),
        })
    }

    pub fn respond_tool_confirmation(
        &self,
        session_id: &str,
        confirmation_id: &str,
        req: RespondToolConfirmationRequest,
    ) -> Result<RespondToolConfirmationReply, ChatHubError> {
        let session = self.database.session(session_id)?;
        let slot = self.slot_for(session_id);
        let inbox = {
            let state = slot.state.lock().unwrap();
            if let Some(expected) = req.expected_revision {
                ensure!(state.revision == expected, StaleSnafu);
            }
            state.confirmation.clone()
        };
        let Some(inbox) = inbox else {
            return InvalidSnafu {
                message: "no pending tool confirmation is active for this session",
            }
            .fail();
        };
        ensure!(
            inbox.resolve(confirmation_id, req.approved, req.reason),
            InvalidSnafu {
                message: format!("tool confirmation `{confirmation_id}` is not pending"),
            }
        );
        let state = slot.state.lock().unwrap();
        let snapshot = state.snapshot(session, self.database.context_tokens(session_id)?);
        Ok(RespondToolConfirmationReply {
            snapshot: Box::new(snapshot),
        })
    }

    pub fn cancel_session(&self, session_id: &str) -> Result<SessionSnapshot, ChatHubError> {
        let session = self.database.session(session_id)?;
        let slot = self.slot_for(session_id);
        let close_confirmation = {
            let mut state = slot.state.lock().unwrap();
            let mut close_confirmation = None;
            if state.running {
                state.cancel.store(true, Ordering::Release);
                state.phase = SessionPhase::Stopping;
                if let Some(inbox) = &state.steering {
                    inbox.close();
                }
                close_confirmation = state.confirmation.clone();
                state.revision = state.revision.saturating_add(1);
            }
            close_confirmation
        };
        if let Some(inbox) = close_confirmation {
            inbox.close();
        }
        self.model_selection
            .lock()
            .unwrap()
            .cancellation()
            .cancel_active();
        let state = slot.state.lock().unwrap();
        Ok(state.snapshot(session, self.database.context_tokens(session_id)?))
    }

    pub fn recover_session(
        &self,
        session_id: &str,
        request: RecoveryRequest,
    ) -> Result<SessionSnapshot, ChatHubError> {
        let _session = self.database.session(session_id)?;
        let slot = self.slot_for(session_id);
        let mut state = slot.state.lock().unwrap();
        if let Some(expected) = request.expected_revision {
            ensure!(state.revision == expected, StaleSnafu);
        }
        let retained = state.retained.as_ref().ok_or(ChatHubError::MissingReply)?;
        let invocation = retained.invocation.clone();
        let abandon = matches!(request.action, RecoveryAction::Discard);
        let mut resolution = match &retained.inner {
            RetainedInner::Ready(pending) => ReconciledCompletion {
                state: CompletionState::Uncommitted(pending.clone()),
                diagnostics: vec![],
            },
            RetainedInner::Exited(exit) => self.database.reconcile_result(
                &invocation,
                exit.reply.clone().map(Ok),
                exit.reason,
                if exit.stderr.is_empty() {
                    "runner exited without completion"
                } else {
                    &exit.stderr
                },
            )?,
        };
        if let CompletionState::Uncommitted(pending) = resolution.state {
            resolution.state = if abandon {
                self.database.abandon_recovered(&pending)?;
                self.database
                    .reconcile_result(&invocation, None, TurnExit::Cancelled, "reply discarded")?
                    .state
            } else {
                CompletionState::Committed(self.database.save_recovered(pending)?)
            };
        }
        state.retained = None;
        state.history_version = state.history_version.saturating_add(1);
        let mut diagnostics: Vec<String> = resolution
            .diagnostics
            .iter()
            .map(ToString::to_string)
            .collect();
        let (phase, detail, notice, result_json, saved_flag) = match &resolution.state {
            CompletionState::Committed(saved) => {
                let phase = if saved.result.status == "succeeded" {
                    SessionPhase::Succeeded
                } else {
                    SessionPhase::Failed
                };
                if let Some(err) = &saved.result.error {
                    diagnostics.push(err.clone());
                }
                let result_json = serde_json::to_value(&saved.result).ok();
                (phase, saved.result.error.clone(), None, result_json, true)
            }
            CompletionState::Finished(turn) => {
                let phase = if matches!(turn.state.as_str(), "cancelled" | "interrupted") {
                    SessionPhase::Cancelled
                } else {
                    SessionPhase::Failed
                };
                if let Some(err) = &turn.error {
                    diagnostics.push(err.clone());
                }
                (
                    phase,
                    turn.error.clone(),
                    Some(format!("Turn {}. Ctrl+P for recovery", turn.state)),
                    None,
                    false,
                )
            }
            _ => (
                SessionPhase::Cancelled,
                Some("reply discarded".into()),
                Some("Turn cancelled. Ctrl+P for recovery".into()),
                None,
                false,
            ),
        };
        state.phase = phase;
        state.detail.clone_from(&detail);
        let updated_session = self.database.session(session_id)?;
        let context_tokens = self.database.context_tokens(session_id)?;
        let history_version = state.history_version;
        let elapsed_ms = state.elapsed_ms;
        state.push_event(
            session_id,
            true,
            SessionEvent::TurnFinished {
                invocation: invocation_dto(&invocation),
                phase,
                detail,
                notice,
                diagnostics,
                result: result_json,
                saved: saved_flag,
                elapsed_ms,
                history_version,
                next_sequence: updated_session.next_sequence,
                context_tokens,
                session: Box::new(session_dto(updated_session.clone())),
                retained: None,
                stderr: String::new(),
                capture_error: None,
                exit_code: None,
                signal: None,
            },
            &slot.tx,
        );
        Ok(state.snapshot(updated_session, context_tokens))
    }

    pub fn ack_returned(&self, session_id: &str, returned_id: u64) {
        let slot = self.slot_for(session_id);
        let mut state = slot.state.lock().unwrap();
        state.returned.retain(|item| item.id != returned_id);
    }

    pub fn reload(&self, active_session_hint: Option<&str>) -> Result<ReloadReply, ChatHubError> {
        ensure!(!self.closed.load(Ordering::Acquire), ClosedSnafu);
        // If a specific session is currently active, queue the reload FIFO behind its active turn.
        if let Some(session_id) = active_session_hint {
            let slot = self.slot_for(session_id);
            let mut state = slot.state.lock().unwrap();
            if state.running && !state.cancel.load(Ordering::Acquire) {
                let wire_id = self.alloc_id();
                if let Some(queue) = state.next_turns.as_mut() {
                    queue.enqueue(QueuedEntry {
                        wire_id,
                        client_id: None,
                        kind: QueuedKind::Reload,
                    })?;
                    let followups = state.pending_followups();
                    let steering = state.pending_steering();
                    state.push_event(
                        session_id,
                        true,
                        SessionEvent::QueueUpdated {
                            followups,
                            steering,
                        },
                        &slot.tx,
                    );
                    return Ok(ReloadReply {
                        disposition: ReloadDisposition::Queued { id: Some(wire_id) },
                        server: None,
                        warning: None,
                    });
                }
            }
        }

        let (server, warning) = self.reload_now()?;
        Ok(ReloadReply {
            disposition: ReloadDisposition::Completed,
            server: Some(Box::new(server)),
            warning,
        })
    }

    fn reload_now(&self) -> Result<(ServerInfo, Option<String>), ChatHubError> {
        self.model_selection
            .lock()
            .unwrap()
            .cancellation()
            .cancel_active();
        let current_launch = Arc::clone(&self.runtime.read().unwrap().launch);
        let (new_launch, mut new_selection) = {
            let current_ms = self.model_selection.lock().unwrap();
            current_launch.reload_with_selection(&current_ms)?
        };
        mf_tui::run::ObservationView::new(new_launch.runner.description())
            .map_err(|source| ChatRunError::Observation { source })?;
        let warning = new_selection
            .commit_startup_preferences()
            .err()
            .map(|e| e.to_string());
        let loading_default_model = new_selection.needs_default_model();
        let active_model = if loading_default_model {
            None
        } else {
            new_selection.display_model()
        };
        let active_context_window = active_model
            .as_deref()
            .and_then(|m| new_selection.cached_context_window(m).flatten());
        let description_json =
            serde_json::to_value(new_launch.runner.description()).context(JsonSnafu)?;
        let workflow_name = new_launch
            .executable
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();

        *self.model_selection.lock().unwrap() = new_selection;
        {
            let mut rt = self.runtime.write().unwrap();
            rt.launch = Arc::new(new_launch);
            rt.description_json = description_json;
            rt.workflow_name = workflow_name;
            rt.active_model = active_model;
            rt.active_context_window = active_context_window;
            rt.loading_default_model = loading_default_model;
        }
        let server = self.server_info();
        self.emit_global(WsServerMessage::GlobalEvent {
            event: GlobalEvent::WorkflowReloaded {
                flow: self.config.flow_name.clone(),
                server: Box::new(server.clone()),
                warning: warning.clone(),
            },
        });
        Ok((server, warning))
    }

    pub fn subscribe_session(
        &self,
        session_id: &str,
        after_seq: Option<u64>,
    ) -> Result<
        (
            SessionSubscribeResult,
            broadcast::Receiver<SessionEventEnvelope>,
        ),
        ChatHubError,
    > {
        let session = self.database.session(session_id)?;
        let context_tokens = self.database.context_tokens(session_id)?;
        let slot = self.slot_for(session_id);
        let rx = slot.tx.subscribe();
        let state = slot.state.lock().unwrap();
        if let Some(after) = after_seq {
            if after == state.event_seq {
                return Ok((SessionSubscribeResult::Events(Vec::new()), rx));
            }
            if let Some(first) = state.events_ring.front()
                && after >= first.seq.saturating_sub(1)
                && after < state.event_seq
            {
                let missed: Vec<_> = state
                    .events_ring
                    .iter()
                    .filter(|e| e.seq > after)
                    .cloned()
                    .collect();
                return Ok((SessionSubscribeResult::Events(missed), rx));
            }
        }
        Ok((
            SessionSubscribeResult::Snapshot(Box::new(state.snapshot(session, context_tokens))),
            rx,
        ))
    }

    pub fn subscribe_session_observation(
        &self,
        session_id: &str,
    ) -> (
        Option<ObservationBuffer>,
        broadcast::Receiver<ObservationBuffer>,
    ) {
        let slot = self.slot_for(session_id);
        let rx = slot.obs_tx.subscribe();
        let current = slot.state.lock().unwrap().observation.clone();
        (current, rx)
    }

    fn spawn_session_worker(
        self: &Arc<Self>,
        slot: Arc<SessionSlot>,
        session: Session,
        invocation: Invocation,
        prompt: String,
        retry_of: Option<String>,
    ) {
        let hub = Arc::clone(self);
        if let Ok(handle) = thread::Builder::new()
            .name(format!("mf-chat-sess-{}", invocation.call_id))
            .spawn(move || {
                hub.run_session_loop(slot, session, invocation, prompt, retry_of);
            })
        {
            let mut workers = self.workers.lock().unwrap();
            for done in workers.extract_if(.., |h| h.is_finished()) {
                let _ = done.join();
            }
            workers.push(handle);
        }
    }

    fn run_session_loop(
        &self,
        slot: Arc<SessionSlot>,
        mut session: Session,
        mut invocation: Invocation,
        mut prompt: String,
        mut retry_of: Option<String>,
    ) {
        let mut queued = false;
        loop {
            let admitted = Arc::new(AtomicBool::new(false));
            let turn_outcome = self.execute_single_turn(
                &slot,
                &session,
                &invocation,
                &prompt,
                retry_of.take(),
                queued,
                Arc::clone(&admitted),
            );

            let (committed_opt, finished_event, has_retained) = match turn_outcome {
                Ok(done) => done,
                Err(error) => {
                    let mut unsent = Vec::new();
                    if queued && !admitted.load(Ordering::Acquire) {
                        unsent.push((None, std::mem::take(&mut prompt)));
                    }
                    let mut state = slot.state.lock().unwrap();
                    if let Some(mut queue) = state.next_turns.take() {
                        for item in queue.stop() {
                            if let QueuedKind::Prompt(text) = item.kind {
                                unsent.push((item.client_id, text));
                            }
                        }
                    }
                    state.running = false;
                    state.phase = SessionPhase::Failed;
                    state.detail = Some(error.to_string());
                    state.elapsed_ms = state
                        .started_at
                        .take()
                        .map(|s| s.elapsed().as_millis() as u64);
                    state.compacting = false;
                    state.steering = None;
                    state.steering_entries.clear();
                    state.confirmation = None;
                    for (client_id, text) in unsent {
                        let returned = ReturnedInput {
                            id: self.alloc_id(),
                            text,
                            kind: ReturnedInputKind::NextTurn,
                            invocation: None,
                            target_client_id: client_id,
                        };
                        state.returned.push_back(returned.clone());
                        state.push_event(
                            &slot.session_id,
                            true,
                            SessionEvent::UnsentReturned { returned },
                            &slot.tx,
                        );
                    }
                    let updated_session = self
                        .database
                        .session(&slot.session_id)
                        .unwrap_or_else(|_| session.clone());
                    let context_tokens = self
                        .database
                        .context_tokens(&slot.session_id)
                        .ok()
                        .flatten();
                    state.history_version = state.history_version.saturating_add(1);
                    let hv = state.history_version;
                    let elapsed = state.elapsed_ms;
                    state.push_event(
                        &slot.session_id,
                        true,
                        SessionEvent::TurnFinished {
                            invocation: invocation_dto(&invocation),
                            phase: SessionPhase::Failed,
                            detail: Some(error.to_string()),
                            notice: Some(error.to_string()),
                            diagnostics: vec![error.to_string()],
                            result: None,
                            saved: false,
                            elapsed_ms: elapsed,
                            history_version: hv,
                            next_sequence: updated_session.next_sequence,
                            context_tokens,
                            session: Box::new(session_dto(updated_session)),
                            retained: None,
                            stderr: String::new(),
                            capture_error: None,
                            exit_code: None,
                            signal: None,
                        },
                        &slot.tx,
                    );
                    return;
                }
            };

            // Determine next queue step (supporting queued /reload and follow-up prompts).
            let next_step = {
                let mut state = slot.state.lock().unwrap();
                let may_continue = !self.closed.load(Ordering::Acquire)
                    && !state.cancel.load(Ordering::Acquire)
                    && !has_retained;
                let mut took_reload = false;
                if may_continue && let Some(queue) = state.next_turns.as_mut() {
                    while queue
                        .take_front_if(|e| matches!(e.kind, QueuedKind::Reload))
                        .is_some()
                    {
                        took_reload = true;
                    }
                }
                if took_reload {
                    // Emit finished event for the preceding turn before running reload.
                    state.push_event(&slot.session_id, true, finished_event, &slot.tx);
                    drop(state);
                    let reload_ok = self.reload_now().is_ok();
                    let mut state = slot.state.lock().unwrap();
                    let next = if reload_ok {
                        state
                            .next_turns
                            .as_mut()
                            .and_then(|q| q.advance(committed_opt.as_ref()))
                    } else {
                        None
                    };
                    if let Some(claimed) = next {
                        let wire_id = claimed.message.wire_id;
                        let next_inv = claimed.invocation.clone();
                        state.push_event(
                            &slot.session_id,
                            true,
                            SessionEvent::NextTurnClaimed {
                                id: wire_id,
                                invocation: invocation_dto(&next_inv),
                            },
                            &slot.tx,
                        );
                        let followups = state.pending_followups();
                        let steering = state.pending_steering();
                        state.push_event(
                            &slot.session_id,
                            false,
                            SessionEvent::QueueUpdated {
                                followups,
                                steering,
                            },
                            &slot.tx,
                        );
                        Some(claimed)
                    } else {
                        self.stop_session_queue(&slot, &mut state);
                        None
                    }
                } else {
                    let next = state
                        .next_turns
                        .as_mut()
                        .and_then(|q| q.advance(committed_opt.as_ref().filter(|_| may_continue)));
                    if let Some(claimed) = next {
                        let wire_id = claimed.message.wire_id;
                        let next_inv = claimed.invocation.clone();
                        state.push_event(
                            &slot.session_id,
                            true,
                            SessionEvent::NextTurnClaimed {
                                id: wire_id,
                                invocation: invocation_dto(&next_inv),
                            },
                            &slot.tx,
                        );
                        state.push_event(&slot.session_id, true, finished_event, &slot.tx);
                        let followups = state.pending_followups();
                        let steering = state.pending_steering();
                        state.push_event(
                            &slot.session_id,
                            false,
                            SessionEvent::QueueUpdated {
                                followups,
                                steering,
                            },
                            &slot.tx,
                        );
                        Some(claimed)
                    } else {
                        self.stop_session_queue(&slot, &mut state);
                        state.push_event(&slot.session_id, true, finished_event, &slot.tx);
                        None
                    }
                }
            };

            let Some(claimed) = next_step else {
                return;
            };
            invocation = claimed.invocation;
            prompt = match claimed.message.kind {
                QueuedKind::Prompt(text) => text,
                QueuedKind::Reload => continue,
            };
            queued = true;
            if let Ok(reloaded_session) = self.database.session(&slot.session_id) {
                session = reloaded_session;
            }
            {
                let mut state = slot.state.lock().unwrap();
                state.phase = SessionPhase::Running;
                state.active_invocation = Some(invocation.clone());
                state.active_prompt = Some(prompt.clone());
                state.active_placement = Some(UserPlacementDto::Queued);
                state.started_at = Some(Instant::now());
                state.elapsed_ms = None;
                state.compacting = false;
                state.detail = None;
                state.tool_executions.clear();
                state.preview.begin(invocation.clone());
            }
        }
    }

    fn stop_session_queue(&self, slot: &Arc<SessionSlot>, state: &mut SessionRuntimeState) {
        if let Some(mut queue) = state.next_turns.take() {
            for item in queue.stop() {
                if let QueuedKind::Prompt(text) = item.kind {
                    let returned = ReturnedInput {
                        id: self.alloc_id(),
                        text,
                        kind: ReturnedInputKind::NextTurn,
                        invocation: None,
                        target_client_id: item.client_id,
                    };
                    state.returned.push_back(returned.clone());
                    state.push_event(
                        &slot.session_id,
                        true,
                        SessionEvent::UnsentReturned { returned },
                        &slot.tx,
                    );
                }
            }
        }
        state.running = false;
        state.steering = None;
        state.steering_entries.clear();
        state.confirmation = None;
        let followups = state.pending_followups();
        let steering = state.pending_steering();
        state.push_event(
            &slot.session_id,
            false,
            SessionEvent::QueueUpdated {
                followups,
                steering,
            },
            &slot.tx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_single_turn(
        &self,
        slot: &Arc<SessionSlot>,
        session: &Session,
        invocation: &Invocation,
        prompt: &str,
        retry_of: Option<String>,
        queued_prompt: bool,
        admitted: Arc<AtomicBool>,
    ) -> Result<(Option<mf_chat::Completion>, SessionEvent, bool), ChatHubError> {
        let (launch, description_json) = {
            let rt = self.runtime.read().unwrap();
            (Arc::clone(&rt.launch), rt.description_json.clone())
        };
        let (parameters, context_windows) = {
            let ms = self.model_selection.lock().unwrap();
            let params = mf_runtime::resolve_workflow_inputs(
                &launch.contract.parameters,
                ms.effective_parameters(),
                |name| std::env::var_os(name),
            )?;
            (params, ms.context_windows())
        };
        let cancel_flag = {
            let state = slot.state.lock().unwrap();
            Arc::clone(&state.cancel)
        };
        ensure!(
            !cancel_flag.load(Ordering::Acquire) && !self.closed.load(Ordering::Acquire),
            InvalidSnafu {
                message: "turn cancelled before launch",
            }
        );

        let draft_writer = Arc::new(Mutex::new(
            launch
                .contract
                .has_previews()
                .then(|| DraftWriter::open(&self.database, invocation.clone()).ok())
                .flatten(),
        ));
        let captured = Arc::new(Mutex::new(None::<CapturedTurn>));
        let cancellation = StreamCancellation::default();
        let tool_metrics = ToolExecutionMetrics::default();
        let compaction = mf_chat::CompactionActivity::default();

        let inbox = launch
            .contract
            .supports_steering
            .then(|| mf_chat::SteeringInbox::new(invocation.clone()));
        let confirmation_inbox = launch.contract.supports_tool_confirmation.then(|| {
            let slot_confirm = Arc::clone(slot);
            mf_chat::ToolConfirmationInbox::with_on_change(invocation.clone(), move || {
                let mut state = slot_confirm.state.lock().unwrap();
                let confirmations = state.pending_confirmations();
                state.push_event(
                    &slot_confirm.session_id,
                    true,
                    SessionEvent::ToolConfirmationsUpdated { confirmations },
                    &slot_confirm.tx,
                );
            })
        });
        {
            let mut state = slot.state.lock().unwrap();
            state.steering = inbox.clone();
            state.steering_entries.clear();
            state.confirmation = confirmation_inbox.clone();
        }

        let obs_run_id = RunId::new();
        let obs_run_id_str = obs_run_id.to_string();
        let obs_workflow_id = launch.runner.description().workflow_id.to_string();
        if let Some(store) = &self.config.observation_store {
            let _ = store.record_run_started(&StartedObservationRun {
                run_id: obs_run_id_str.clone(),
                target: ObservationTarget::Session {
                    session_id: session.id.clone(),
                },
                flow: self.config.flow_name.clone(),
                workflow_id: obs_workflow_id.clone(),
                description: description_json.clone(),
                started_at_ms: unix_ms(),
                inputs: Vec::new(),
            });
        }
        let obs_buffer = ObservationBuffer::new_with_store(
            ObservationTarget::Session {
                session_id: session.id.clone(),
            },
            obs_run_id_str.clone(),
            obs_workflow_id,
            description_json,
            self.config.max_observation_bytes,
            self.config.observation_store.clone(),
        );

        let backend = ServerExternalBackend {
            launch: Arc::clone(&launch),
            parameters,
            cancellation: cancellation.clone(),
            closed: Arc::clone(&self.closed),
            cancel: Arc::clone(&cancel_flag),
            slot: Arc::clone(slot),
            obs_run_id,
            obs_buffer: obs_buffer.clone(),
            draft_writer: Arc::clone(&draft_writer),
            captured: Arc::clone(&captured),
            actor_hub: self.config.actor_hub.clone(),
        };

        let request = mf_chat::nodes::BeginTurnInputs {
            database_path: self
                .database
                .path()
                .to_str()
                .ok_or_else(|| {
                    InvalidSnafu {
                        message: "database path must be UTF-8",
                    }
                    .build()
                })?
                .into(),
            session_id: session.id.clone(),
            turn_id: invocation.turn_id.clone(),
            call_id: invocation.call_id.clone(),
            prompt: prompt.into(),
            model: ModelIdentity {
                profile: session.profile.clone(),
                model: None,
            },
            retry_of,
            result_alternatives: Some(launch.contract.alternatives),
        };

        let preview_consumer = launch.contract.has_previews().then(|| {
            let slot_p = Arc::clone(slot);
            let inv_p = invocation.clone();
            let outer = cancellation.clone();
            let closed = Arc::clone(&self.closed);
            let cancel = Arc::clone(&cancel_flag);
            let seal_writer = Arc::clone(&draft_writer);
            mf_chat::PreviewConsumer::new(move |event, cancel_token| {
                if cancel.load(Ordering::Acquire) || closed.load(Ordering::Acquire) {
                    outer.cancel(
                        mf_runtime::StreamExecutionSnafu {
                            message: "chat request cancelled",
                        }
                        .build(),
                    );
                }
                if let Some(error) = outer.failure().or_else(|| cancel_token.failure()) {
                    return Err(error.into());
                }
                if let Ok(delta_json) = serde_json::to_value(&event.delta) {
                    let mut state = slot_p.state.lock().unwrap();
                    state.preview.apply_delta(&event.delta);
                    state.push_event(
                        &slot_p.session_id,
                        false,
                        SessionEvent::PreviewDelta {
                            invocation: invocation_dto(&inv_p),
                            delta: delta_json,
                        },
                        &slot_p.tx,
                    );
                }
                Ok(())
            })
            .with_draft_seal(move || {
                if let Some(writer) = seal_writer.lock().unwrap().take() {
                    let _ = writer.seal();
                }
            })
        });

        let slot_admit = Arc::clone(slot);
        let session_admit = session.clone();
        let inv_admit = invocation.clone();
        let prompt_admit = prompt.to_owned();
        let placement_admit = if queued_prompt {
            UserPlacementDto::Queued
        } else {
            UserPlacementDto::Prompt
        };

        // Background poller for compaction status and steering delivery transitions during the turn.
        let stop_poller = Arc::new(AtomicBool::new(false));
        let poller_handle = {
            let stop = Arc::clone(&stop_poller);
            let slot_c = Arc::clone(slot);
            let inv_c = invocation.clone();
            let comp = compaction.clone();
            thread::Builder::new()
                .name("mf-chat-turn-watch".into())
                .spawn(move || {
                    let mut prev_compacting = false;
                    let mut prev_steering: Vec<PendingEntry> = Vec::new();
                    while !stop.load(Ordering::Acquire) {
                        let active = comp.is_compacting();
                        if active != prev_compacting {
                            prev_compacting = active;
                            let mut state = slot_c.state.lock().unwrap();
                            state.compacting = active;
                            state.push_event(
                                &slot_c.session_id,
                                false,
                                SessionEvent::CompactingChanged {
                                    invocation: invocation_dto(&inv_c),
                                    active,
                                },
                                &slot_c.tx,
                            );
                        }
                        {
                            let mut state = slot_c.state.lock().unwrap();
                            let current_steering = state.pending_steering();
                            if current_steering != prev_steering {
                                let live_wire_ids: Vec<u64> =
                                    current_steering.iter().map(|e| e.id).collect();
                                state
                                    .steering_entries
                                    .retain(|e| live_wire_ids.contains(&e.wire_id));
                                let followups = state.pending_followups();
                                prev_steering.clone_from(&current_steering);
                                state.push_event(
                                    &slot_c.session_id,
                                    false,
                                    SessionEvent::QueueUpdated {
                                        followups,
                                        steering: current_steering,
                                    },
                                    &slot_c.tx,
                                );
                            }
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                })
                .ok()
        };

        let resolution = mf_chat::workflow::run_observed_conversation(
            &self.database,
            request,
            Arc::new(backend),
            cancellation,
            true,
            &mf_chat::CompactionConfig::default(),
            None,
            mf_chat::workflow::ConversationPresentation {
                queued_prompt,
                on_admitted: Some(Box::new(move || {
                    admitted.store(true, Ordering::Release);
                    let mut state = slot_admit.state.lock().unwrap();
                    state.push_event(
                        &slot_admit.session_id,
                        true,
                        SessionEvent::Submitted {
                            session: session_dto(session_admit),
                            invocation: invocation_dto(&inv_admit),
                            prompt: prompt_admit,
                            placement: placement_admit,
                        },
                        &slot_admit.tx,
                    );
                })),
                steering: inbox,
                confirmation: confirmation_inbox,
                preview: preview_consumer,
                context_windows,
                tools: Some(tool_metrics),
                compaction,
            },
        );

        stop_poller.store(true, Ordering::Release);
        if let Some(handle) = poller_handle {
            let _ = handle.join();
        }

        // Close any lingering tool confirmation broker and return unclaimed steering messages.
        let ended_confirmation = {
            let mut state = slot.state.lock().unwrap();
            state.confirmation.take()
        };
        if let Some(ended) = ended_confirmation {
            ended.close();
            let mut state = slot.state.lock().unwrap();
            state.push_event(
                &slot.session_id,
                false,
                SessionEvent::ToolConfirmationsUpdated {
                    confirmations: Vec::new(),
                },
                &slot.tx,
            );
        }
        {
            let mut state = slot.state.lock().unwrap();
            if let Some(ended) = state.steering.take() {
                ended.close();
                let unsent = ended.take_unsent();
                let entries = std::mem::take(&mut state.steering_entries);
                for text in unsent {
                    let client_id = entries
                        .iter()
                        .find(|e| e.text == text)
                        .and_then(|e| e.client_id.clone());
                    let returned = ReturnedInput {
                        id: self.alloc_id(),
                        text,
                        kind: ReturnedInputKind::Steering,
                        invocation: Some(invocation_dto(invocation)),
                        target_client_id: client_id,
                    };
                    state.returned.push_back(returned.clone());
                    state.push_event(
                        &slot.session_id,
                        true,
                        SessionEvent::UnsentReturned { returned },
                        &slot.tx,
                    );
                }
            }
            state.compacting = false;
        }

        if matches!(
            &resolution,
            Err(_)
                | Ok(ReconciledCompletion {
                    state: CompletionState::Uncommitted(_),
                    ..
                })
        ) && let Some(writer) = draft_writer.lock().unwrap().take()
        {
            let _ = writer.seal();
        }

        let captured_outcome = captured.lock().unwrap().take();
        let (exit_code, signal, stderr, capture_error) = match &captured_outcome {
            Some(c) => (
                c.status.code(),
                c.status.signal(),
                c.stderr.clone(),
                c.capture_error.clone(),
            ),
            None => (None, None, String::new(), None),
        };
        let elapsed_ms = slot
            .state
            .lock()
            .unwrap()
            .started_at
            .take()
            .map(|s| s.elapsed().as_millis() as u64);
        obs_buffer.mark_finished(
            exit_code,
            signal,
            elapsed_ms.unwrap_or(0),
            capture_error.clone(),
        );
        if let Some(store) = &self.config.observation_store {
            let run_state = match &resolution {
                Ok(ReconciledCompletion {
                    state: CompletionState::Committed(saved),
                    ..
                }) if saved.result.status == "succeeded" => {
                    mf_protocol::workflow::RunState::Succeeded
                }
                Ok(ReconciledCompletion {
                    state: CompletionState::Committed(saved),
                    ..
                }) if saved.result.status == "cancelled" => {
                    mf_protocol::workflow::RunState::Cancelled
                }
                _ => mf_protocol::workflow::RunState::Failed,
            };
            let _ = store.record_run_finished(&FinishedObservationRun {
                run_id: obs_run_id_str,
                state: run_state,
                finished_at_ms: unix_ms(),
                exit_code,
                signal,
                stdout: String::new(),
                stderr: stderr.clone(),
                error: resolution.as_ref().err().map(ToString::to_string),
                capture_error: capture_error.clone(),
            });
        }

        let (
            committed_opt,
            phase,
            detail,
            notice,
            diagnostics,
            result_json,
            saved_flag,
            retained_state,
        ) = match resolution {
            Ok(ReconciledCompletion {
                state: CompletionState::Committed(saved),
                diagnostics,
            }) => {
                let mut diag: Vec<String> = diagnostics.iter().map(ToString::to_string).collect();
                if let Some(error) = &saved.result.error {
                    diag.push(error.clone());
                }
                let phase = if saved.result.status == "succeeded" {
                    SessionPhase::Succeeded
                } else {
                    SessionPhase::Failed
                };
                let detail = saved.result.error.clone();
                let result_json = serde_json::to_value(&saved.result).ok();
                (
                    Some(saved),
                    phase,
                    detail,
                    None,
                    diag,
                    result_json,
                    true,
                    None,
                )
            }
            Ok(ReconciledCompletion {
                state: CompletionState::Uncommitted(pending),
                diagnostics,
            }) => {
                let mut diag: Vec<String> = diagnostics.iter().map(ToString::to_string).collect();
                if let Some(error) = &pending.completion.result.error {
                    diag.push(error.clone());
                }
                let result_json = serde_json::to_value(&pending.completion.result).ok();
                let summary = retained_summary_from_result(
                    invocation,
                    &pending.completion.result,
                    true,
                    diag.first().cloned(),
                    diag.clone(),
                )?;
                (
                    None,
                    SessionPhase::Unsaved,
                    Some("The terminal result is in memory. Saving retries storage only.".into()),
                    Some("Result not saved. Ctrl+P to save or discard it".into()),
                    diag,
                    result_json,
                    false,
                    Some(RetainedState {
                        invocation: invocation.clone(),
                        inner: RetainedInner::Ready(pending),
                        summary,
                    }),
                )
            }
            Ok(ReconciledCompletion {
                state: CompletionState::Finished(turn),
                diagnostics,
            }) => {
                let mut diag: Vec<String> = diagnostics.iter().map(ToString::to_string).collect();
                if let Some(error) = &turn.error {
                    diag.push(error.clone());
                }
                let phase = if matches!(turn.state.as_str(), "cancelled" | "interrupted") {
                    SessionPhase::Cancelled
                } else {
                    SessionPhase::Failed
                };
                let notice = Some(format!("Turn {}. Ctrl+P for recovery", turn.state));
                (None, phase, turn.error, notice, diag, None, false, None)
            }
            Ok(ReconciledCompletion {
                state: CompletionState::NotBegun,
                diagnostics,
            }) => {
                let diag: Vec<String> = diagnostics.iter().map(ToString::to_string).collect();
                let msg = diag
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "turn was not admitted".into());
                (
                    None,
                    SessionPhase::Failed,
                    Some(msg),
                    Some("Turn did not start".into()),
                    diag,
                    None,
                    false,
                    None,
                )
            }
            Err(error) => {
                if let Some(outcome) = captured_outcome {
                    let can_save = outcome.reply.is_some();
                    let diag = vec![error.to_string()];
                    let result_json = outcome
                        .reply
                        .as_ref()
                        .and_then(|reply| serde_json::to_value(reply).ok());
                    let summary = if let Some(reply) = &outcome.reply {
                        retained_summary_from_result(
                            invocation,
                            reply,
                            true,
                            Some(error.to_string()),
                            diag.clone(),
                        )?
                    } else {
                        RetainedSummary {
                            invocation: invocation_dto(invocation),
                            status: "failed".into(),
                            messages: Vec::new(),
                            usages: Vec::new(),
                            footer: None,
                            compaction: None,
                            error: Some(error.to_string()),
                            can_save: false,
                            result: None,
                            diagnostics: diag.clone(),
                        }
                    };
                    (
                        None,
                        if can_save {
                            SessionPhase::Unsaved
                        } else {
                            SessionPhase::Failed
                        },
                        Some(error.to_string()),
                        Some("Result needs recovery. Ctrl+P to save or discard it".into()),
                        diag,
                        result_json,
                        false,
                        Some(RetainedState {
                            invocation: invocation.clone(),
                            inner: RetainedInner::Exited(outcome),
                            summary,
                        }),
                    )
                } else {
                    return Err(error.into());
                }
            }
        };

        let updated_session = self.database.session(&session.id)?;
        let context_tokens = self.database.context_tokens(&session.id)?;
        let retained_summary = retained_state.as_ref().map(|r| r.summary.clone());
        let has_retained = retained_state.is_some();

        let history_version = {
            let mut state = slot.state.lock().unwrap();
            state.phase = phase;
            state.detail.clone_from(&detail);
            state.elapsed_ms = elapsed_ms;
            state.retained = retained_state;
            state.history_version = state.history_version.saturating_add(1);
            state.history_version
        };

        let finished_event = SessionEvent::TurnFinished {
            invocation: invocation_dto(invocation),
            phase,
            detail,
            notice,
            diagnostics,
            result: result_json,
            saved: saved_flag,
            elapsed_ms,
            history_version,
            next_sequence: updated_session.next_sequence,
            context_tokens,
            session: Box::new(session_dto(updated_session)),
            retained: retained_summary.map(Box::new),
            stderr,
            capture_error,
            exit_code,
            signal,
        };

        Ok((committed_opt, finished_event, has_retained))
    }

    pub fn shutdown(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.model_selection.lock().unwrap().cancellation().cancel();
        let mut confirmations_to_close = Vec::new();
        {
            let sessions = self.sessions.lock().unwrap();
            for slot in sessions.values() {
                let state = slot.state.lock().unwrap();
                state.cancel.store(true, Ordering::Release);
                if let Some(inbox) = &state.steering {
                    inbox.close();
                }
                if let Some(inbox) = &state.confirmation {
                    confirmations_to_close.push(inbox.clone());
                }
            }
        }
        for inbox in confirmations_to_close {
            inbox.close();
        }
        let workers = std::mem::take(&mut *self.workers.lock().unwrap());
        for handle in workers {
            let _ = handle.join();
        }
        // Cleanly abandon any remaining retained uncommitted results on shutdown.
        let sessions = self.sessions.lock().unwrap();
        for slot in sessions.values() {
            let mut state = slot.state.lock().unwrap();
            if let Some(retained) = state.retained.take() {
                match retained.inner {
                    RetainedInner::Ready(pending) => {
                        let _ = self.database.abandon_recovered(&pending);
                    }
                    RetainedInner::Exited(_) => {
                        let _ = self.database.reconcile_result(
                            &retained.invocation,
                            None,
                            TurnExit::Cancelled,
                            "server shut down before reply was saved",
                        );
                    }
                }
            }
        }
    }
}

struct ServerExternalBackend {
    launch: Arc<ChatLaunch>,
    parameters: mf_runtime::WorkflowArguments,
    cancellation: StreamCancellation,
    closed: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    slot: Arc<SessionSlot>,
    obs_run_id: RunId,
    obs_buffer: ObservationBuffer,
    draft_writer: Arc<Mutex<Option<DraftWriter>>>,
    captured: Arc<Mutex<Option<CapturedTurn>>>,
    actor_hub: Option<Arc<ActorHub>>,
}

impl ServerExternalBackend {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire) || self.closed.load(Ordering::Acquire)
    }
}

impl mf_chat::ConversationBackend for ServerExternalBackend {
    fn supports_steering(&self) -> bool {
        self.launch.contract.supports_steering
    }

    fn supports_tool_confirmation(&self) -> bool {
        self.launch.contract.supports_tool_confirmation
    }

    fn registered_workflow(
        &self,
    ) -> Option<(
        &mf_runtime::WorkflowManifest,
        &mf_runtime::WorkflowArguments,
    )> {
        Some((self.launch.runner.manifest(), &self.parameters))
    }

    fn builtin_title_parameters(&self) -> Option<mf_runtime::WorkflowArguments> {
        self.launch
            .contract
            .builtin_title_parameters(&self.parameters)
    }

    fn builtin_compaction_parameters(&self) -> Option<mf_runtime::WorkflowArguments> {
        self.launch
            .contract
            .builtin_compaction_parameters(&self.parameters)
    }

    fn invoke(
        &self,
        invocation: &Invocation,
        request: mf_chat::ConversationInputs,
        context: &mut mf_runtime::ExecutionContext,
        preview: Option<&mut dyn FnMut(PreviewDelta) -> Result<(), ChatError>>,
        observer: Option<&mf_telemetry::observation::Observer>,
    ) -> Result<ConversationResult, ChatError> {
        self.invoke_with_callbacks(
            invocation,
            request,
            context,
            preview,
            observer,
            Default::default(),
        )
    }

    fn invoke_with_callbacks(
        &self,
        _: &Invocation,
        _: mf_chat::ConversationInputs,
        context: &mut mf_runtime::ExecutionContext,
        mut preview: Option<&mut dyn FnMut(PreviewDelta) -> Result<(), ChatError>>,
        _: Option<&mf_telemetry::observation::Observer>,
        callbacks: mf_runtime::callback::HostCallbacks,
    ) -> Result<ConversationResult, ChatError> {
        let mut decoder = mf_chat::contract::ConversationOutputDecoder::new(&self.launch.contract);
        let actor_grant = match &self.actor_hub {
            Some(hub) => hub
                .ensure_bindings(
                    self.launch.runner.executable(),
                    &self.launch.runner.manifest().descriptor.actor_bindings,
                )
                .boxed()
                .context(mf_chat::BackendSnafu {
                    outcome: TurnExit::Failed,
                    reply: None,
                })?,
            None => None,
        };
        let execution = RunnerInvocation {
            runner: &self.launch.runner,
            arguments: context.workflow_arguments(),
            verbose: self.launch.options.run.verbose,
            snapshots: true,
            host_io: Some(context.portals()),
            callbacks,
        }
        .run_batches_with_tap_and_actors(
            context.cancellation(),
            Some(self.obs_run_id),
            Some(self.obs_buffer.tap()),
            actor_grant.as_ref(),
            |_local_obs| {
                // Publish this turn's ObservationBuffer to the session slot and live subscribers.
                {
                    let mut state = self.slot.state.lock().unwrap();
                    state.observation = Some(self.obs_buffer.clone());
                }
                let _ = self.slot.obs_tx.send(self.obs_buffer.clone());
            },
            |records| {
                let mut batch = Vec::new();
                let mut forward = |batch: &mut Vec<PreviewDelta>| -> Result<(), ChatError> {
                    if batch.is_empty() {
                        return Ok(());
                    }
                    if let Some(writer) = self.draft_writer.lock().unwrap().as_mut() {
                        let _ = writer.append(batch);
                    }
                    if let Some(consume) = preview.as_mut() {
                        for delta in batch.drain(..) {
                            consume(delta)?;
                        }
                    } else {
                        batch.clear();
                    }
                    Ok(())
                };
                for record in records {
                    match decoder.accept(record) {
                        Ok(Some(delta)) => batch.push(delta),
                        Ok(None) => continue,
                        Err(error) => {
                            forward(&mut batch)?;
                            return Err(error);
                        }
                    }
                    if batch.len() == 32 {
                        forward(&mut batch)?;
                    }
                }
                forward(&mut batch)
            },
            || {
                if self.cancelled() {
                    self.cancellation.cancel(
                        mf_runtime::StreamExecutionSnafu {
                            message: "chat request cancelled",
                        }
                        .build(),
                    );
                    return true;
                }
                false
            },
        );

        let failure_outcome = match execution.as_ref().err() {
            Some(RunnerError::Cancelled { .. }) => TurnExit::Cancelled,
            Some(RunnerError::Run {
                source: RunError::Supervise { .. },
            }) => TurnExit::Interrupted,
            _ => TurnExit::Failed,
        };
        let RunnerCompletion {
            outcome,
            protocol_failure,
        } = execution.boxed().context(mf_chat::BackendSnafu {
            outcome: failure_outcome,
            reply: None,
        })?;
        if !outcome.stderr.is_empty() {
            self.obs_buffer
                .push_output(ObservationStream::Stderr, outcome.stderr.clone());
        }
        let response = decoder.finish().map(|mut response| {
            outcome.call_events.apply(&mut response.usages);
            response
        });
        let invalid_records = response.is_err() && outcome.capture_failure.is_none();
        let reason = if (protocol_failure.is_some() || invalid_records)
            && context.cancellation().failure().is_none()
            && !self.cancelled()
        {
            TurnExit::Failed
        } else if outcome.interrupted {
            TurnExit::Cancelled
        } else if outcome.status.code().is_none() {
            TurnExit::Interrupted
        } else {
            TurnExit::Failed
        };
        let failure: Option<Box<dyn std::error::Error + Send + Sync>> =
            if let Some(error) = protocol_failure {
                Some(error.into())
            } else if let Some(error) = outcome.capture_failure {
                Some(error.into())
            } else if !outcome.status.success() && !invalid_records {
                Some(
                    mf_chat::CaptureSnafu {
                        message: "workflow process exited unsuccessfully",
                    }
                    .build()
                    .into(),
                )
            } else {
                None
            };
        *self.captured.lock().unwrap() = Some(CapturedTurn {
            status: outcome.status,
            reason,
            stderr: outcome.stderr,
            capture_error: outcome.capture_error,
            reply: response.as_ref().ok().cloned(),
        });
        let (result, reply) = match failure {
            Some(error) => (Err(error), response.ok().map(Box::new)),
            None => (response.boxed(), None),
        };
        result.context(mf_chat::BackendSnafu {
            outcome: reason,
            reply,
        })
    }
}

// --- DTO conversions ---

fn validate_input(text: &str) -> Result<(), ChatHubError> {
    ensure!(
        !text.trim().is_empty() && text.len() <= MAX_INPUT_BYTES,
        InvalidSnafu {
            message: "input must be nonblank UTF-8 of at most 256 KiB",
        }
    );
    Ok(())
}

fn summarize_line(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(92)
        .collect()
}

fn stored_elapsed(turn: &mf_chat::Turn) -> Option<u64> {
    turn.finished_at?
        .checked_sub(turn.created_at)?
        .try_into()
        .ok()
}

fn session_dto(s: Session) -> SessionInfo {
    SessionInfo {
        id: s.id,
        profile: s.profile,
        title: s.title,
        title_source: s.title_source,
        title_revision: s.title_revision,
        system: s.system,
        archived: s.archived,
        created_at: s.created_at,
        updated_at: s.updated_at,
        next_sequence: s.next_sequence,
        context_revision: s.context_revision,
    }
}

fn invocation_dto(inv: &Invocation) -> InvocationInfo {
    InvocationInfo {
        session_id: inv.session_id.clone(),
        turn_id: inv.turn_id.clone(),
        call_id: inv.call_id.clone(),
    }
}

fn turn_footer(usages: &[CallUsage]) -> Option<TurnFooter> {
    let summary = CallSummary::conversation(usages);
    (summary.calls() > 0).then(|| TurnFooter {
        full: summary.line(u16::MAX),
        compact: summary.line(0),
        wide_at: FULL_FOOTER_COLUMNS,
    })
}

fn compaction_dto(status: CompactionStatus) -> CompactionStatusDto {
    match status {
        CompactionStatus::Attempted => CompactionStatusDto::Attempted,
        CompactionStatus::Failed => CompactionStatusDto::Failed,
        CompactionStatus::Checkpoint { tokens_before } => {
            CompactionStatusDto::Checkpoint { tokens_before }
        }
    }
}

fn placement_dto(placement: UserPlacement) -> UserPlacementDto {
    match placement {
        UserPlacement::Prompt => UserPlacementDto::Prompt,
        UserPlacement::Steering => UserPlacementDto::Steering,
        UserPlacement::Queued => UserPlacementDto::Queued,
    }
}

fn call_frame_dto(frame: &AgentCallFrame) -> AgentCallFrameDto {
    AgentCallFrameDto {
        model_call_id: frame.model_call_id.clone(),
        tool_call_id: frame.tool_call_id.clone(),
        name: frame.name.clone(),
    }
}

fn agent_run_summary_dto(run: &AgentRunSummary) -> AgentRunSummaryDto {
    AgentRunSummaryDto {
        id: run.id.clone(),
        turn_id: run.turn_id.clone(),
        parent_run_id: run.parent_run_id.clone(),
        parent_model_call_id: run.parent_model_call_id.clone(),
        parent_tool_call_id: run.parent_tool_call_id.clone(),
        agent_name: run.agent_name.clone(),
        model: run.model.clone(),
        depth: run.depth,
        state: run.state.clone(),
        started_at: run.started_at,
        finished_at: run.finished_at,
        duration_ms: run.duration_ms,
        error: run.error.clone(),
        message_count: run.message_count,
        assistant_rounds: run.assistant_rounds,
        tool_call_count: run.tool_call_count,
        child_run_count: run.child_run_count,
        input_tokens: run.input_tokens,
        output_tokens: run.output_tokens,
        total_tokens: run.total_tokens,
        llm_calls: run.llm_calls,
    }
}

fn live_subagent_dto(run: &mf_tui::chat::LiveSubAgentRun) -> LiveSubAgentRunDto {
    LiveSubAgentRunDto {
        call_path: run.call_path.iter().map(call_frame_dto).collect(),
        call_path_key: run.call_path_key.clone(),
        parent_call_path_key: run.parent_call_path_key.clone(),
        parent_tool_call_id: run.parent_tool_call_id.clone(),
        agent_name: run.agent_name.clone(),
        model: run.model.clone(),
        state: run.state.clone(),
        started_at: run.started_at,
        finished_at: run.finished_at,
        duration_ms: run.duration_ms,
        error: run.error.clone(),
        messages: run
            .messages
            .iter()
            .filter_map(|m| serde_json::to_value(m).ok())
            .collect(),
        active_text: run.active_text.clone(),
        active_tool_name: run.active_tool_name.clone(),
        active_tool_output: run.active_tool_output.clone(),
        assistant_rounds: run.assistant_rounds,
        tool_call_count: run.tool_call_count,
        input_tokens: run.input_tokens,
        output_tokens: run.output_tokens,
        total_tokens: run.total_tokens,
        llm_calls: run.llm_calls,
    }
}

fn preview_segment_dto(seg: &display::PreviewSegment) -> Result<PreviewSegmentDto, ChatHubError> {
    let text = seg.text.load()?;
    let tool = if let Some(output) = &seg.output {
        Some(ToolCallPreviewDto {
            index: 0,
            id: Some(output.tool_call_id.clone()),
            name: Some(output.name.clone()),
            output: true,
        })
    } else {
        seg.tool.as_ref().map(|t| ToolCallPreviewDto {
            index: t.index,
            id: t.id.clone(),
            name: t.name.clone(),
            output: false,
        })
    };
    Ok(PreviewSegmentDto {
        model_call_id: seg.model_call_id.clone(),
        tool,
        text,
    })
}

fn display_message_dto(msg: &display::Message) -> Result<DisplayMessageDto, ChatHubError> {
    Ok(match msg {
        display::Message::User { content, placement } => DisplayMessageDto::User {
            content: content.load()?,
            placement: placement_dto(*placement),
        },
        display::Message::System(content) => DisplayMessageDto::System {
            content: content.load()?,
        },
        display::Message::Assistant { content, tools } => {
            let mut out_tools = Vec::with_capacity(tools.len());
            for tool in tools {
                out_tools.push(DisplayToolDto {
                    id: tool.id.clone(),
                    name: tool.name.clone(),
                    arguments: tool.arguments.load()?,
                });
            }
            DisplayMessageDto::Assistant {
                content: content.load()?,
                tools: out_tools,
            }
        }
        display::Message::ToolResult { id, content, bytes } => DisplayMessageDto::ToolResult {
            id: id.clone(),
            content: content.load()?,
            bytes: *bytes,
        },
    })
}

fn display_record_dto(
    record: &display::Record,
    footer: Option<TurnFooter>,
) -> Result<DisplayRecordDto, ChatHubError> {
    let unfinished = record
        .unfinished
        .iter()
        .map(|s| preview_segment_dto(s))
        .collect::<Result<Vec<_>, _>>()?;
    let usages = record
        .usages
        .as_ref()
        .map(|list| {
            list.iter()
                .map(|u| serde_json::to_value(u).context(JsonSnafu))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    Ok(DisplayRecordDto {
        id: record.id.to_string(),
        turn_id: record.turn_id.clone(),
        sequence: record.sequence,
        turn_state: record.turn_state.clone(),
        ends_turn: record.ends_turn,
        message: display_message_dto(&record.message)?,
        unfinished,
        usages,
        footer,
        compaction: record.compaction.map(compaction_dto),
        subagents: record.subagents.iter().map(agent_run_summary_dto).collect(),
    })
}

fn retained_summary_from_result(
    invocation: &Invocation,
    result: &ConversationResult,
    can_save: bool,
    fallback_error: Option<String>,
    diagnostics: Vec<String>,
) -> Result<RetainedSummary, ChatHubError> {
    let (staged, _) = display::stage(result.display_messages().to_vec());
    let messages = staged
        .iter()
        .map(display_message_dto)
        .collect::<Result<Vec<_>, _>>()?;
    let usages = result
        .usages
        .iter()
        .map(|u| serde_json::to_value(u).context(JsonSnafu))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RetainedSummary {
        invocation: invocation_dto(invocation),
        status: result.status.clone(),
        messages,
        usages,
        footer: turn_footer(&result.usages),
        compaction: result.compaction_status().map(compaction_dto),
        error: result.error.clone().or(fallback_error),
        can_save,
        result: serde_json::to_value(result).ok(),
        diagnostics,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};
    use mf_chat::{
        ChatMessage, ConversationBackend, MessageUpdate, SubAgentEvent, SubAgentEventEnvelope,
        SubAgentMessageCommitted, SubAgentRunFinished, SubAgentRunStarted, SubAgentUsageRecorded,
        TextDelta, ToolCallDelta, ToolOutputContext, ToolOutputUpdate, UsageAttribution,
    };
    use mf_runtime::{CompiledGraph, ValueType, WorkflowArguments, WorkflowManifest};
    use mf_tui::run::RunOptions;
    use mfn_llm::{
        ToolCall,
        test_support::{Reply, Server as ModelsServer},
    };
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

    const HOSTED_RUNNER: &str = r#"#!/usr/bin/env python3
import json, os, signal, socket, sys, time
from pathlib import Path
grant = json.loads(os.environ['MF_RUNNER_RPC_V1'])
sock = socket.socket(socket.AF_UNIX)
sock.connect(grant['socket'])
wire = sock.makefile('rb')
def send(frame): sock.sendall(json.dumps(frame).encode() + b'\n')
send({'get_inputs': {}})
_inputs = json.loads(wire.readline())
def emit(record): send({'output': record})
def finish():
    send({'flush': {}})
    assert json.loads(wire.readline()) == {'flushed': True}
"#;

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

    fn write_runner(path: &Path, manifest: &WorkflowManifest, script: &str) {
        let script_path = path.with_extension("script");
        fs::write(&script_path, script).unwrap();
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o700)).unwrap();
        let source_dir = tempfile::tempdir().unwrap();
        let bytes = manifest.to_bytes().unwrap();
        let code = format!(
            r#"
use std::os::unix::process::CommandExt;
#[used]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mf_manifest"))]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".mf_manifest"))]
static MANIFEST: [u8; {length}] = {bytes:?};
fn main() {{
    std::hint::black_box(&MANIFEST);
    let error = std::process::Command::new({script_path:?})
        .args(std::env::args_os().skip(1))
        .exec();
    panic!("fixture script failed: {{error}}");
}}
"#,
            length = bytes.len()
        );
        let rust_file = source_dir.path().join("runner.rs");
        fs::write(&rust_file, code).unwrap();
        let output = Command::new("rustc")
            .arg("--edition=2024")
            .arg(&rust_file)
            .arg("-o")
            .arg(path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn write_script(exe: &Path, script: &str) {
        let script_path = exe.with_extension("script");
        fs::write(&script_path, script).unwrap();
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn chat_manifest() -> WorkflowManifest {
        WorkflowManifest::from_graph(
            &CompiledGraph {
                definition: serde_json::from_value(json!({
                    "version": "2026-10-03",
                    "dependencies": {},
                    "nodes": [
                        {"id": "params", "kind": "builtin.identity", "config": {}},
                        {"id": "start", "kind": "builtin.llm", "config": {"model": "fixture-model"}}
                    ],
                    "outputs": [{"name": "append", "node": "start", "port": "append"}]
                }))
                .unwrap(),
                execution_order: vec!["params".into(), "start".into()],
                relations: Default::default(),
                children: Default::default(),
            },
            serde_json::from_value(json!({
                "inputs": {
                    "start": {
                        "messages": {
                            "type": ValueType::List(Box::new(ValueType::Object)),
                            "required": true
                        }
                    },
                    "params": {
                        "extra_env": {
                            "type": "string",
                            "required": false,
                            "binding": {
                                "env": "MF_CHAT_HUB_TEST_ENV",
                                "default": "fallback",
                                "secret": false
                            }
                        }
                    }
                },
                "stdin": {}
            }))
            .unwrap(),
        )
        .unwrap()
    }

    fn live_manifest() -> WorkflowManifest {
        let mut manifest = chat_manifest();
        manifest.descriptor.description.execution =
            Some(mf_telemetry::description::ExecutionDescription {
                mode: mf_telemetry::description::ExecutionMode::Stream,
            });
        manifest.definition.outputs.push(
            serde_json::from_value(json!({"name": "answer", "node": "start", "port": "delta"}))
                .unwrap(),
        );
        manifest
    }

    fn model_selectable_manifest() -> WorkflowManifest {
        WorkflowManifest::from_graph(
            &CompiledGraph {
                definition: serde_json::from_value(json!({
                    "version": "2026-10-03",
                    "dependencies": {},
                    "nodes": [
                        {"id": "params", "kind": "builtin.identity", "config": {}},
                        {"id": "start", "kind": "builtin.llm", "config": {"model": "fixture-model"}}
                    ],
                    "outputs": [{"name": "append", "node": "start", "port": "append"}]
                }))
                .unwrap(),
                execution_order: vec!["params".into(), "start".into()],
                relations: Default::default(),
                children: Default::default(),
            },
            serde_json::from_value(json!({
                "inputs": {
                    "start": {
                        "messages": {
                            "type": ValueType::List(Box::new(ValueType::Object)),
                            "required": true
                        }
                    },
                    "params": {
                        "model": {
                            "type": "string",
                            "required": true,
                            "binding": {"default": "fallback-model", "secret": false}
                        },
                        "base_url": {
                            "type": "string",
                            "required": true,
                            "binding": {"default": "", "secret": false}
                        },
                        "api_key": {
                            "type": "string",
                            "required": false,
                            "binding": {"default": "", "secret": true}
                        }
                    }
                },
                "stdin": {}
            }))
            .unwrap(),
        )
        .unwrap()
    }

    fn open_elf_hub(dir: &Path, manifest: &WorkflowManifest, args: Vec<String>) -> Arc<ChatHub> {
        let exe = dir.join("chat.elf");
        fs::write(&exe, elf_with_manifest(&manifest.to_bytes().unwrap())).unwrap();
        let config = ChatHubConfig::new(
            exe,
            ChatOptions {
                database_path: dir.join("chat.sqlite"),
                profile: "default".into(),
                run: RunOptions {
                    arguments: args.into_iter().map(Into::into).collect(),
                    ..Default::default()
                },
            },
        );
        ChatHub::open(config).unwrap()
    }

    fn wait_for_event(
        rx: &mut broadcast::Receiver<SessionEventEnvelope>,
        mut predicate: impl FnMut(&SessionEvent) -> bool,
    ) -> SessionEventEnvelope {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(env) if predicate(&env.event) => return env,
                Ok(env) => {
                    seen.push(env.event);
                    continue;
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for session event; seen={seen:?}"
                    );
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    fn wait_idle(hub: &ChatHub, session_id: &str) -> SessionSnapshot {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let snap = hub.session_state(session_id).unwrap();
            if !snap.phase.running() {
                return snap;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for idle session"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn error_replies_input_validation_and_queued_entries_cover_all_variants() {
        let input_err = mf_runtime::WorkflowInputSchema::default()
            .validate(&WorkflowArguments(BTreeMap::from([(
                "x.y".into(),
                mf_runtime::ValueRef::from("v"),
            )])))
            .unwrap_err();
        let json_err = serde_json::from_str::<serde_json::Value>("{").unwrap_err();

        let cases: [(ChatHubError, StatusCode, ErrorCode); 14] = [
            (ChatHubError::Stale, StatusCode::CONFLICT, ErrorCode::Stale),
            (ChatHubError::Busy, StatusCode::CONFLICT, ErrorCode::Busy),
            (
                ChatHubError::Capacity { limit: 4 },
                StatusCode::TOO_MANY_REQUESTS,
                ErrorCode::CapacityExceeded,
            ),
            (
                ChatHubError::Closed,
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorCode::Closed,
            ),
            (
                ChatHubError::Domain {
                    source: ChatError::SessionMissing { id: "s1".into() },
                },
                StatusCode::NOT_FOUND,
                ErrorCode::NotFound,
            ),
            (
                ChatHubError::Domain {
                    source: ChatError::TurnMissing { id: "t1".into() },
                },
                StatusCode::NOT_FOUND,
                ErrorCode::NotFound,
            ),
            (
                ChatHubError::Invalid {
                    message: "bad".into(),
                },
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
            ),
            (
                ChatHubError::NextTurnClosed,
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
            ),
            (
                ChatHubError::SteeringClosed,
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
            ),
            (
                ChatHubError::MissingReply,
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
            ),
            (
                ChatHubError::Inputs { source: input_err },
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
            ),
            (
                ChatHubError::Domain {
                    source: ChatError::Invalid {
                        field: "f",
                        reason: "r",
                    },
                },
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
            ),
            (
                ChatHubError::Domain {
                    source: ChatError::SessionArchived { id: "s2".into() },
                },
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
            ),
            (
                ChatHubError::Json { source: json_err },
                StatusCode::INTERNAL_SERVER_ERROR,
                ErrorCode::Internal,
            ),
        ];
        for (err, expected_status, expected_code) in cases {
            let (status, reply) = err.to_reply();
            assert_eq!(status, expected_status);
            assert_eq!(reply.code, expected_code);
            assert!(!reply.message.is_empty());
        }

        assert!(validate_input("hello").is_ok());
        assert!(validate_input("   \n\t ").is_err());
        assert!(validate_input(&"a".repeat(MAX_INPUT_BYTES + 1)).is_err());

        let prompt_entry = QueuedEntry {
            wire_id: 1,
            client_id: None,
            kind: QueuedKind::Prompt("follow-up".into()),
        };
        let reload_entry = QueuedEntry {
            wire_id: 2,
            client_id: None,
            kind: QueuedKind::Reload,
        };
        assert_eq!(prompt_entry.as_ref(), "follow-up");
        assert_eq!(reload_entry.as_ref(), "/reload");
        assert_eq!(summarize_line("first line\nsecond"), "first line");
        assert_eq!(summarize_line(&"z".repeat(120)).chars().count(), 92);
    }

    #[test]
    fn preview_state_merges_deltas_tracks_subagents_and_evicts_event_ring() {
        let mut preview = ServerPreviewState::default();
        let inv = Invocation::new("sess-1");
        preview.begin(inv);

        // Text deltas for the same model_call_id merge into one segment.
        preview.apply_delta(&PreviewDelta::Text {
            delta: TextDelta {
                model_call_id: "mc-1".into(),
                text: "hello ".into(),
            },
        });
        preview.apply_delta(&PreviewDelta::Text {
            delta: TextDelta {
                model_call_id: "mc-1".into(),
                text: "world".into(),
            },
        });

        // ToolCall deltas merge by (model_call_id, index) and fill late id/name hints.
        preview.apply_delta(&PreviewDelta::ToolCall {
            delta: ToolCallDelta {
                model_call_id: "mc-1".into(),
                index: 0,
                arguments: "{\"cmd\":".into(),
                id: None,
                name: None,
            },
        });
        preview.apply_delta(&PreviewDelta::ToolCall {
            delta: ToolCallDelta {
                model_call_id: "mc-1".into(),
                index: 0,
                arguments: "\"ls\"}".into(),
                id: Some("tc-1".into()),
                name: Some("bash".into()),
            },
        });

        // ToolOutput deltas replace existing snapshot by tool_call_id.
        preview.apply_delta(&PreviewDelta::ToolOutput {
            delta: ToolOutputUpdate {
                context: ToolOutputContext {
                    model_call_id: "mc-1".into(),
                    tool_call_id: "tc-1".into(),
                    name: "bash".into(),
                },
                value: "line 1".into(),
            },
        });
        preview.apply_delta(&PreviewDelta::ToolOutput {
            delta: ToolOutputUpdate {
                context: ToolOutputContext {
                    model_call_id: "mc-1".into(),
                    tool_call_id: "tc-1".into(),
                    name: "bash".into(),
                },
                value: "line 1\nline 2".into(),
            },
        });

        // SubAgent deltas populate live_subagent_dto and call_frame_dto in snapshot().
        let path = vec![AgentCallFrame {
            model_call_id: "mc-1".into(),
            tool_call_id: "tc-sub".into(),
            name: "researcher".into(),
        }];
        for event in [
            SubAgentEvent::RunStarted {
                data: SubAgentRunStarted {
                    agent_name: "researcher".into(),
                    model: Some("sub-model".into()),
                    started_at: Some(100),
                },
            },
            SubAgentEvent::Text {
                delta: TextDelta {
                    model_call_id: "sub-mc".into(),
                    text: "thinking".into(),
                },
            },
            SubAgentEvent::ToolCall {
                delta: ToolCallDelta {
                    model_call_id: "sub-mc".into(),
                    index: 0,
                    arguments: "{}".into(),
                    id: Some("sub-tc".into()),
                    name: Some("read".into()),
                },
            },
            SubAgentEvent::ToolOutput {
                delta: ToolOutputUpdate {
                    context: ToolOutputContext {
                        model_call_id: "sub-mc".into(),
                        tool_call_id: "sub-tc".into(),
                        name: "read".into(),
                    },
                    value: "ok".into(),
                },
            },
            SubAgentEvent::Message {
                data: SubAgentMessageCommitted {
                    message: ChatMessage::Assistant {
                        content: "done".into(),
                        tool_calls: None,
                        metadata: None,
                    },
                },
            },
            SubAgentEvent::Usage {
                data: SubAgentUsageRecorded {
                    usage: CallUsage {
                        attribution: None,
                        started_at: Some(101),
                        timing: None,
                        call_id: "sub-mc".into(),
                        node: None,
                        model: "sub-model".into(),
                        usage: Some(BTreeMap::from([
                            ("input_tokens".into(), 10),
                            ("output_tokens".into(), 5),
                        ])),
                        error: None,
                    },
                },
            },
            SubAgentEvent::RunFinished {
                data: SubAgentRunFinished {
                    status: "succeeded".into(),
                    error: None,
                    finished_at: Some(250),
                    duration_ms: Some(150),
                },
            },
        ] {
            preview.apply_delta(&PreviewDelta::SubAgent {
                delta: SubAgentEventEnvelope {
                    call_path: path.clone(),
                    event,
                },
            });
        }

        let snap = preview.snapshot();
        assert_eq!(snap.segments.len(), 3);
        assert_eq!(snap.segments[0].text, "hello world");
        assert_eq!(snap.segments[1].text, "{\"cmd\":\"ls\"}");
        assert_eq!(
            snap.segments[1].tool.as_ref().and_then(|t| t.id.as_deref()),
            Some("tc-1")
        );
        assert_eq!(
            snap.segments[1]
                .tool
                .as_ref()
                .and_then(|t| t.name.as_deref()),
            Some("bash")
        );
        assert_eq!(snap.segments[2].text, "line 1\nline 2");
        assert_eq!(snap.subagents.len(), 1);
        assert_eq!(snap.subagents[0].agent_name, "researcher");
        assert_eq!(snap.subagents[0].call_path.len(), 1);
        assert_eq!(snap.subagents[0].total_tokens, 15);
        assert_eq!(snap.subagents[0].messages.len(), 1);

        // SessionRuntimeState event ring stays bounded at EVENT_RING_LIMIT.
        let (tx, _) = broadcast::channel(16);
        let mut state = SessionRuntimeState::default();
        for _ in 0..(EVENT_RING_LIMIT + 3) {
            state.push_event(
                "sess-1",
                false,
                SessionEvent::QueueUpdated {
                    followups: Vec::new(),
                    steering: Vec::new(),
                },
                &tx,
            );
        }
        assert_eq!(state.events_ring.len(), EVENT_RING_LIMIT);
        assert_eq!(state.events_ring.front().unwrap().seq, 4);
    }

    #[test]
    fn dto_conversions_cover_compaction_system_messages_output_previews_and_retained_summary() {
        assert_eq!(
            compaction_dto(CompactionStatus::Attempted),
            CompactionStatusDto::Attempted
        );
        assert_eq!(
            compaction_dto(CompactionStatus::Failed),
            CompactionStatusDto::Failed
        );
        assert_eq!(
            compaction_dto(CompactionStatus::Checkpoint {
                tokens_before: Some(12_000),
            }),
            CompactionStatusDto::Checkpoint {
                tokens_before: Some(12_000),
            }
        );
        assert_eq!(
            placement_dto(UserPlacement::Prompt),
            UserPlacementDto::Prompt
        );
        assert_eq!(
            placement_dto(UserPlacement::Steering),
            UserPlacementDto::Steering
        );
        assert_eq!(
            placement_dto(UserPlacement::Queued),
            UserPlacementDto::Queued
        );

        let output_seg = display::PreviewSegment {
            model_call_id: "mc-1".into(),
            text: display::Text::inline("out".into()),
            tool: None,
            output: Some(ToolOutputContext {
                model_call_id: "mc-1".into(),
                tool_call_id: "tc-1".into(),
                name: "bash".into(),
            }),
        };
        let output_dto = preview_segment_dto(&output_seg).unwrap();
        assert_eq!(
            output_dto.tool,
            Some(ToolCallPreviewDto {
                index: 0,
                id: Some("tc-1".into()),
                name: Some("bash".into()),
                output: true,
            })
        );

        let sys_dto = display_message_dto(&display::Message::System(display::Text::inline(
            "sys".into(),
        )))
        .unwrap();
        assert_eq!(
            sys_dto,
            DisplayMessageDto::System {
                content: "sys".into(),
            }
        );

        let inv = Invocation::new("sess-1");
        let mut metadata = BTreeMap::new();
        metadata.insert(
            "compaction".into(),
            mf_runtime::ValueRef::from(json!({"tokens_before": 9000})),
        );
        let result = ConversationResult {
            status: "succeeded".into(),
            update: MessageUpdate::ReplaceContext {
                context_messages: vec![ChatMessage::User {
                    content: "summary".into(),
                    metadata: Some(metadata),
                }],
                display_messages: vec![ChatMessage::Assistant {
                    content: "final answer".into(),
                    tool_calls: None,
                    metadata: None,
                }],
            },
            usages: vec![CallUsage {
                attribution: Some(UsageAttribution {
                    purpose: Some("compaction".into()),
                    profile: Some("default".into()),
                }),
                started_at: Some(10),
                timing: None,
                call_id: "c1".into(),
                node: None,
                model: "m1".into(),
                usage: Some(BTreeMap::from([
                    ("input_tokens".into(), 100),
                    ("output_tokens".into(), 50),
                ])),
                error: None,
            }],
            error: None,
            title: None,
        };
        let summary = retained_summary_from_result(
            &inv,
            &result,
            true,
            Some("fallback".into()),
            vec!["diag".into()],
        )
        .unwrap();
        assert_eq!(
            summary.compaction,
            Some(CompactionStatusDto::Checkpoint {
                tokens_before: Some(9000),
            })
        );
        assert_eq!(summary.error.as_deref(), Some("fallback"));
        assert!(summary.can_save);
        assert_eq!(summary.messages.len(), 1);
    }

    #[test]
    fn session_lifecycle_hydration_subagent_pages_and_event_replay() {
        let dir = tempfile::tempdir().unwrap();
        let hub = open_elf_hub(dir.path(), &chat_manifest(), Vec::new());

        let s1 = hub
            .create_session(CreateSessionRequest {
                prompt_title: Some("First prompt title".into()),
                max_title_chars: Some(24),
                ..Default::default()
            })
            .unwrap();
        let s2 = hub
            .create_session(CreateSessionRequest {
                title: Some("Second".into()),
                system: Some("be concise".into()),
                ..Default::default()
            })
            .unwrap();
        let s3 = hub
            .create_session(CreateSessionRequest {
                title: Some("Third".into()),
                ..Default::default()
            })
            .unwrap();
        let s4 = hub
            .create_session(CreateSessionRequest {
                title: Some("Fourth".into()),
                ..Default::default()
            })
            .unwrap();

        // Update session (rename, archive, restore) and test after_seq replay.
        let updated = hub
            .update_session(
                &s1.id,
                UpdateSessionRequest {
                    title: Some("Renamed".into()),
                    archived: Some(true),
                },
            )
            .unwrap();
        assert_eq!(updated.title, "Renamed");
        assert!(updated.archived);
        assert_eq!(hub.list_sessions(true, 10, None).unwrap().sessions.len(), 1);

        let restored = hub
            .update_session(
                &s1.id,
                UpdateSessionRequest {
                    title: None,
                    archived: Some(false),
                },
            )
            .unwrap();
        assert!(!restored.archived);

        hub.update_session(
            &s1.id,
            UpdateSessionRequest {
                title: Some("Renamed Again".into()),
                archived: None,
            },
        )
        .unwrap();

        let (up_to_date, _) = hub.subscribe_session(&s1.id, Some(3)).unwrap();
        assert!(matches!(up_to_date, SessionSubscribeResult::Events(ev) if ev.is_empty()));
        let (missed, _) = hub.subscribe_session(&s1.id, Some(1)).unwrap();
        assert!(matches!(missed, SessionSubscribeResult::Events(ev) if ev.len() == 2));
        let (out_of_range, _) = hub.subscribe_session(&s1.id, Some(999)).unwrap();
        assert!(matches!(out_of_range, SessionSubscribeResult::Snapshot(_)));
        let (full, _) = hub.subscribe_session(&s1.id, None).unwrap();
        assert!(matches!(full, SessionSubscribeResult::Snapshot(_)));

        // Hydrate historical turn states via hub.database() across fresh sessions.
        let db = hub.database();
        let identity = ModelIdentity {
            profile: "default".into(),
            model: None,
        };
        let t1 = db.begin_turn(&s1.id, "hi", identity.clone(), None).unwrap();
        db.complete_turn(t1.invocation, ConversationResult::assistant("ok"))
            .unwrap();
        let t2 = db
            .begin_turn(&s2.id, "cancel", identity.clone(), None)
            .unwrap();
        db.fail_turn(t2.invocation, "cancelled", "stopped").unwrap();
        let t3 = db
            .begin_turn(&s3.id, "fail", identity.clone(), None)
            .unwrap();
        db.fail_turn(t3.invocation, "failed", "boom").unwrap();
        let t4 = db.begin_turn(&s4.id, "running", identity, None).unwrap();

        assert_eq!(
            hub.session_state(&s2.id).unwrap().phase,
            SessionPhase::Cancelled
        );
        assert_eq!(
            hub.session_state(&s2.id).unwrap().detail.as_deref(),
            Some("stopped")
        );
        assert_eq!(
            hub.session_state(&s3.id).unwrap().phase,
            SessionPhase::Failed
        );
        assert_eq!(
            hub.session_state(&s3.id).unwrap().detail.as_deref(),
            Some("boom")
        );
        assert_eq!(
            hub.session_state(&s4.id).unwrap().phase,
            SessionPhase::Ready
        );

        // Populate parent + child sub-agent runs with messages, usages, and unfinished drafts.
        let parent_path = vec![AgentCallFrame {
            model_call_id: "mc-root".into(),
            tool_call_id: "tc-parent".into(),
            name: "researcher".into(),
        }];
        let child_path = vec![
            parent_path[0].clone(),
            AgentCallFrame {
                model_call_id: "mc-parent".into(),
                tool_call_id: "tc-child".into(),
                name: "reviewer".into(),
            },
        ];
        for (call_path, event) in [
            (
                parent_path.clone(),
                SubAgentEvent::RunStarted {
                    data: SubAgentRunStarted {
                        agent_name: "researcher".into(),
                        model: Some("sub-m".into()),
                        started_at: Some(100),
                    },
                },
            ),
            (
                parent_path.clone(),
                SubAgentEvent::Message {
                    data: SubAgentMessageCommitted {
                        message: ChatMessage::System {
                            content: "sub-system".into(),
                            metadata: None,
                        },
                    },
                },
            ),
            (
                parent_path.clone(),
                SubAgentEvent::Message {
                    data: SubAgentMessageCommitted {
                        message: ChatMessage::User {
                            content: "sub-user".into(),
                            metadata: None,
                        },
                    },
                },
            ),
            (
                parent_path.clone(),
                SubAgentEvent::Message {
                    data: SubAgentMessageCommitted {
                        message: ChatMessage::Assistant {
                            content: "calling tool".into(),
                            tool_calls: Some(vec![ToolCall {
                                id: "sub-tc-1".into(),
                                name: "read".into(),
                                arguments: json!({"path": "a.rs"}).into(),
                            }]),
                            metadata: None,
                        },
                    },
                },
            ),
            (
                parent_path.clone(),
                SubAgentEvent::Message {
                    data: SubAgentMessageCommitted {
                        message: ChatMessage::ToolResult {
                            tool_call_id: "sub-tc-1".into(),
                            content: "file contents".into(),
                            metadata: None,
                        },
                    },
                },
            ),
            (
                parent_path.clone(),
                SubAgentEvent::Usage {
                    data: SubAgentUsageRecorded {
                        usage: CallUsage {
                            attribution: None,
                            started_at: Some(101),
                            timing: None,
                            call_id: "sub-call-1".into(),
                            node: None,
                            model: "sub-m".into(),
                            usage: Some(BTreeMap::from([
                                ("input_tokens".into(), 20),
                                ("output_tokens".into(), 10),
                            ])),
                            error: None,
                        },
                    },
                },
            ),
            (
                child_path.clone(),
                SubAgentEvent::RunStarted {
                    data: SubAgentRunStarted {
                        agent_name: "reviewer".into(),
                        model: Some("sub-m".into()),
                        started_at: Some(110),
                    },
                },
            ),
            (
                child_path,
                SubAgentEvent::RunFinished {
                    data: SubAgentRunFinished {
                        status: "succeeded".into(),
                        error: None,
                        finished_at: Some(150),
                        duration_ms: Some(40),
                    },
                },
            ),
            // Unfinished drafts: text, tool call arguments, and rolling tool output.
            (
                parent_path.clone(),
                SubAgentEvent::Text {
                    delta: TextDelta {
                        model_call_id: "mc-draft".into(),
                        text: "partial answer".into(),
                    },
                },
            ),
            (
                parent_path.clone(),
                SubAgentEvent::ToolCall {
                    delta: ToolCallDelta {
                        model_call_id: "mc-draft".into(),
                        index: 0,
                        arguments: "{\"k\":1}".into(),
                        id: Some("tc-draft".into()),
                        name: Some("bash".into()),
                    },
                },
            ),
            (
                parent_path,
                SubAgentEvent::ToolOutput {
                    delta: ToolOutputUpdate {
                        context: ToolOutputContext {
                            model_call_id: "mc-draft".into(),
                            tool_call_id: "tc-draft".into(),
                            name: "bash".into(),
                        },
                        value: "running...".into(),
                    },
                },
            ),
        ] {
            db.record_subagent_event(&t4.invocation, &SubAgentEventEnvelope { call_path, event })
                .unwrap();
        }

        let runs = db.agent_run_tree(&t4.invocation.turn_id).unwrap();
        let parent_run = runs.iter().find(|r| r.depth == 1).unwrap();
        let page = hub.agent_run_page(&parent_run.id, 0, 100).unwrap();
        assert_eq!(page.run.agent_name, "researcher");
        assert_eq!(page.messages.len(), 4);
        assert_eq!(page.unfinished.len(), 3);
        assert_eq!(page.usages.len(), 1);
        assert_eq!(page.children.len(), 1);
        assert_eq!(page.children[0].agent_name, "reviewer");
        assert!(hub.agent_run_page("missing-run", 0, 10).is_err());

        let display = hub.display_page(&s1.id, 0, 50).unwrap();
        assert_eq!(display.messages.len(), 2);

        hub.shutdown();
    }

    #[test]
    fn model_discovery_selection_context_window_probe_and_reload() {
        let server = ModelsServer::start_models(vec![
            Reply::models(json!([
                {"id": "auto-model", "owned_by": "test-org", "context_window": 32_768}
            ])),
            Reply::models(json!([
                {"id": "auto-model", "owned_by": "test-org", "context_window": 32_768},
                {"id": "listed-model", "owned_by": "test-org", "context_window": 16_384}
            ])),
            Reply::models(json!([
                {"id": "unlisted-model", "owned_by": "test-org", "context_window": 65_536}
            ])),
            Reply::models(json!([
                {"id": "unlisted-model", "owned_by": "test-org", "context_window": 65_536}
            ])),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let manifest = model_selectable_manifest();

        // 1. Open without explicit model -> discovers default model asynchronously.
        let hub1 = open_elf_hub(
            dir.path(),
            &manifest,
            vec!["--params.base_url".into(), server.base_url.clone()],
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let info = hub1.server_info().chat.unwrap();
            if !info.loading_default_model {
                assert_eq!(info.active_model.as_deref(), Some("auto-model"));
                assert_eq!(info.active_context_window, Some(32_768));
                break;
            }
            assert!(Instant::now() < deadline, "default model probe timed out");
            thread::sleep(Duration::from_millis(10));
        }

        // 2. List models and select an uncached model to trigger async context-window probe.
        let listed = hub1.list_models().unwrap();
        assert_eq!(listed.models.len(), 2);
        assert_eq!(listed.models[0].id, "auto-model");

        let selected = hub1
            .select_model(SelectModelRequest {
                model: "unlisted-model".into(),
            })
            .unwrap();
        assert_eq!(selected.model.as_deref(), Some("unlisted-model"));
        assert_eq!(selected.context_window, None);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let info = hub1.server_info().chat.unwrap();
            if info.active_context_window == Some(65_536) {
                break;
            }
            assert!(Instant::now() < deadline, "context window probe timed out");
            thread::sleep(Duration::from_millis(10));
        }
        hub1.shutdown();
        drop(hub1);

        // 3. Reopen with persisted model -> startup probes context window for saved model.
        let hub2 = open_elf_hub(dir.path(), &manifest, Vec::new());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let info = hub2.server_info().chat.unwrap();
            if info.active_context_window == Some(65_536) {
                assert_eq!(info.active_model.as_deref(), Some("unlisted-model"));
                break;
            }
            assert!(Instant::now() < deadline, "startup window probe timed out");
            thread::sleep(Duration::from_millis(10));
        }
        // Closed early-exit path in run_startup_model_probe.
        hub2.closed.store(true, Ordering::Release);
        hub2.run_startup_model_probe();
        hub2.closed.store(false, Ordering::Release);
        hub2.shutdown();

        // 4. Reload when preferences were removed hits loading_default_model == true in reload_now.
        let reload_dir = tempfile::tempdir().unwrap();
        let hub3 = open_elf_hub(reload_dir.path(), &manifest, Vec::new());
        let prefs = reload_dir.path().join("chat.sqlite.preferences.json");
        let _ = fs::remove_file(&prefs);
        let reloaded = hub3.reload(None).unwrap();
        assert_eq!(reloaded.disposition, ReloadDisposition::Completed);
        assert!(reloaded.server.unwrap().chat.unwrap().loading_default_model);
        hub3.shutdown();
    }

    #[test]
    fn queue_steer_withdraw_cancel_ack_and_capacity_controls() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("chat.elf");
        fs::write(
            &exe,
            elf_with_manifest(&chat_manifest().to_bytes().unwrap()),
        )
        .unwrap();
        let mut config = ChatHubConfig::new(
            exe,
            ChatOptions {
                database_path: dir.path().join("chat.sqlite"),
                profile: "default".into(),
                run: RunOptions::default(),
            },
        );
        config.max_active_sessions = 1;
        let hub = ChatHub::open(config).unwrap();

        let s1 = hub
            .create_session(CreateSessionRequest {
                title: Some("S1".into()),
                ..Default::default()
            })
            .unwrap();
        let s2 = hub
            .create_session(CreateSessionRequest {
                title: Some("S2".into()),
                ..Default::default()
            })
            .unwrap();
        let archived = hub
            .create_session(CreateSessionRequest {
                title: Some("Archived".into()),
                ..Default::default()
            })
            .unwrap();
        hub.update_session(
            &archived.id,
            UpdateSessionRequest {
                title: None,
                archived: Some(true),
            },
        )
        .unwrap();

        // Archived submit rejected.
        assert!(matches!(
            hub.submit_turn(
                &archived.id,
                SubmitTurnRequest {
                    prompt: "hello".into(),
                    expected_revision: None,
                    queue_if_busy: false,
                    client_id: None,
                },
            ),
            Err(ChatHubError::Invalid { .. })
        ));

        // Stale revisions rejected across mutation endpoints.
        assert!(matches!(
            hub.submit_turn(
                &s1.id,
                SubmitTurnRequest {
                    prompt: "hi".into(),
                    expected_revision: Some(999),
                    queue_if_busy: false,
                    client_id: None,
                },
            ),
            Err(ChatHubError::Stale)
        ));
        assert!(matches!(
            hub.queue_input(
                &s1.id,
                QueueInputRequest {
                    text: "hi".into(),
                    expected_revision: Some(999),
                    client_id: None,
                },
            ),
            Err(ChatHubError::Stale)
        ));
        assert!(matches!(
            hub.steer_input(
                &s1.id,
                SteerInputRequest {
                    text: "hi".into(),
                    expected_revision: Some(999),
                    client_id: None,
                },
            ),
            Err(ChatHubError::Stale)
        ));
        assert!(matches!(
            hub.recover_session(
                &s1.id,
                RecoveryRequest {
                    action: RecoveryAction::Save,
                    expected_revision: Some(999),
                },
            ),
            Err(ChatHubError::Stale)
        ));

        // Idle queue/steer/withdraw/cancel/retry behavior.
        assert!(matches!(
            hub.queue_input(
                &s1.id,
                QueueInputRequest {
                    text: "hi".into(),
                    expected_revision: None,
                    client_id: None,
                },
            ),
            Err(ChatHubError::NextTurnClosed)
        ));
        assert!(
            hub.withdraw_queue(&s1.id, WithdrawRequest::default())
                .unwrap()
                .text
                .is_none()
        );
        assert!(matches!(
            hub.steer_input(
                &s1.id,
                SteerInputRequest {
                    text: "hi".into(),
                    expected_revision: None,
                    client_id: None,
                },
            ),
            Err(ChatHubError::SteeringClosed)
        ));
        assert!(
            hub.withdraw_steer(&s1.id, WithdrawRequest::default())
                .unwrap()
                .text
                .is_none()
        );
        assert_eq!(
            hub.cancel_session(&s1.id).unwrap().phase,
            SessionPhase::Ready
        );

        // Retry errors: empty session, wrong session turn, stale revision.
        assert!(matches!(
            hub.retry_turn(&s1.id, RetryTurnRequest::default()),
            Err(ChatHubError::Invalid { .. })
        ));
        let failed_on_s2 = hub
            .database()
            .begin_turn(
                &s2.id,
                "prompt on s2",
                ModelIdentity {
                    profile: "default".into(),
                    model: None,
                },
                None,
            )
            .unwrap();
        hub.database()
            .fail_turn(failed_on_s2.invocation.clone(), "failed", "err")
            .unwrap();
        assert!(matches!(
            hub.retry_turn(
                &s1.id,
                RetryTurnRequest {
                    turn_id: Some(failed_on_s2.invocation.turn_id.clone()),
                    expected_revision: None,
                    client_id: None,
                },
            ),
            Err(ChatHubError::Invalid { .. })
        ));
        assert!(matches!(
            hub.retry_turn(
                &s2.id,
                RetryTurnRequest {
                    turn_id: Some(failed_on_s2.invocation.turn_id),
                    expected_revision: Some(999),
                    client_id: None,
                },
            ),
            Err(ChatHubError::Stale)
        ));

        // Simulate an active running turn with queue, steering & tool confirmation on s1.
        let slot1 = hub.slot_for(&s1.id);
        let inv = Invocation::new(&s1.id);
        {
            let confirm_inbox = mf_chat::ToolConfirmationInbox::new(inv.clone());
            let cb = confirm_inbox.callback();
            let args = mf_runtime::WorkflowArguments::try_from(serde_json::json!({
                "params.tool_call_id": "tc-hub-1",
                "params.tool_name": "bash",
                "params.arguments": {"command": "echo hi"},
                "params.decision": "ask_user",
                "params.risk_level": "medium",
                "params.user_authorization": "implied",
                "params.rationale": "Confirm echo."
            }))
            .unwrap();
            let confirm_handle = std::thread::spawn(move || {
                cb.call(&args, &mf_runtime::StreamCancellation::default())
                    .unwrap()
                    .delivered()
            });
            while confirm_inbox.pending().is_empty() {
                std::thread::sleep(Duration::from_millis(5));
            }
            let pending_id = confirm_inbox.pending()[0].id.clone();

            {
                let mut state = slot1.state.lock().unwrap();
                state.running = true;
                state.phase = SessionPhase::Running;
                state.next_turns = Some(NextTurnQueue::new(inv.clone()));
                state.steering = Some(mf_chat::SteeringInbox::new(inv));
                state.confirmation = Some(confirm_inbox);
                state.returned.push_back(ReturnedInput {
                    id: 10,
                    text: "keep".into(),
                    kind: ReturnedInputKind::NextTurn,
                    invocation: None,
                    target_client_id: None,
                });
                state.returned.push_back(ReturnedInput {
                    id: 11,
                    text: "drop".into(),
                    kind: ReturnedInputKind::Steering,
                    invocation: None,
                    target_client_id: None,
                });
            }

            assert!(matches!(
                hub.respond_tool_confirmation(
                    &s1.id,
                    &pending_id,
                    RespondToolConfirmationRequest {
                        approved: true,
                        reason: "ok".into(),
                        expected_revision: Some(999_999),
                        client_id: None,
                    },
                ),
                Err(ChatHubError::Stale)
            ));
            assert!(matches!(
                hub.respond_tool_confirmation(
                    &s1.id,
                    "missing-id",
                    RespondToolConfirmationRequest {
                        approved: true,
                        reason: "ok".into(),
                        expected_revision: None,
                        client_id: None,
                    },
                ),
                Err(ChatHubError::Invalid { .. })
            ));
            let snap_before = hub.session_state(&s1.id).unwrap();
            assert_eq!(snap_before.pending_confirmations.len(), 1);
            let reply = hub
                .respond_tool_confirmation(
                    &s1.id,
                    &pending_id,
                    RespondToolConfirmationRequest {
                        approved: true,
                        reason: "Approved via hub".into(),
                        expected_revision: None,
                        client_id: None,
                    },
                )
                .unwrap();
            assert!(reply.snapshot.pending_confirmations.is_empty());
            let outputs = confirm_handle.join().unwrap();
            assert_eq!(outputs["approved"], serde_json::json!(true));
            assert_eq!(outputs["reason"], serde_json::json!("Approved via hub"));
        }

        // Capacity limit enforced for s2 while s1 is running.
        assert!(matches!(
            hub.submit_turn(
                &s2.id,
                SubmitTurnRequest {
                    prompt: "blocked by capacity".into(),
                    expected_revision: None,
                    queue_if_busy: false,
                    client_id: None,
                },
            ),
            Err(ChatHubError::Capacity { limit: 1 })
        ));

        // Busy submit rejected when queue_if_busy=false, queued when true.
        assert!(matches!(
            hub.submit_turn(
                &s1.id,
                SubmitTurnRequest {
                    prompt: "busy".into(),
                    expected_revision: None,
                    queue_if_busy: false,
                    client_id: None,
                },
            ),
            Err(ChatHubError::Busy)
        ));
        let SubmitTurnReply::Queued { id: q1, .. } = hub
            .submit_turn(
                &s1.id,
                SubmitTurnRequest {
                    prompt: "queued-1".into(),
                    expected_revision: None,
                    queue_if_busy: true,
                    client_id: Some("c1".into()),
                },
            )
            .unwrap()
        else {
            panic!("expected Queued reply");
        };
        let q2 = hub
            .queue_input(
                &s1.id,
                QueueInputRequest {
                    text: "queued-2".into(),
                    expected_revision: None,
                    client_id: None,
                },
            )
            .unwrap()
            .id;
        let reload_reply = hub.reload(Some(&s1.id)).unwrap();
        assert!(matches!(
            reload_reply.disposition,
            ReloadDisposition::Queued { id: Some(_) }
        ));

        // Withdraw queue by explicit id and by LIFO last.
        assert_eq!(
            hub.withdraw_queue(
                &s1.id,
                WithdrawRequest {
                    id: Some(q1),
                    client_id: None,
                },
            )
            .unwrap()
            .text
            .as_deref(),
            Some("queued-1")
        );
        assert_eq!(
            hub.withdraw_queue(&s1.id, WithdrawRequest::default())
                .unwrap()
                .text
                .as_deref(),
            Some("/reload")
        );
        assert_eq!(
            hub.withdraw_queue(
                &s1.id,
                WithdrawRequest {
                    id: Some(q2),
                    client_id: None,
                },
            )
            .unwrap()
            .text
            .as_deref(),
            Some("queued-2")
        );

        // Steer input + withdraw by id and LIFO last.
        let st1 = hub
            .steer_input(
                &s1.id,
                SteerInputRequest {
                    text: "steer-1".into(),
                    expected_revision: None,
                    client_id: Some("c1".into()),
                },
            )
            .unwrap()
            .id;
        let _st2 = hub
            .steer_input(
                &s1.id,
                SteerInputRequest {
                    text: "steer-2".into(),
                    expected_revision: None,
                    client_id: None,
                },
            )
            .unwrap()
            .id;
        assert_eq!(
            hub.withdraw_steer(
                &s1.id,
                WithdrawRequest {
                    id: Some(st1),
                    client_id: None,
                },
            )
            .unwrap()
            .text
            .as_deref(),
            Some("steer-1")
        );
        assert_eq!(
            hub.withdraw_steer(&s1.id, WithdrawRequest::default())
                .unwrap()
                .text
                .as_deref(),
            Some("steer-2")
        );

        // Ack returned removes only the acknowledged ID.
        hub.ack_returned(&s1.id, 11);
        assert_eq!(slot1.state.lock().unwrap().returned.len(), 1);
        assert_eq!(slot1.state.lock().unwrap().returned[0].id, 10);

        // Cancel transitions running session to Stopping and closes steering + queueing.
        let cancelled = hub.cancel_session(&s1.id).unwrap();
        assert_eq!(cancelled.phase, SessionPhase::Stopping);
        assert!(matches!(
            hub.submit_turn(
                &s1.id,
                SubmitTurnRequest {
                    prompt: "after cancel".into(),
                    expected_revision: None,
                    queue_if_busy: true,
                    client_id: None,
                },
            ),
            Err(ChatHubError::NextTurnClosed)
        ));

        slot1.state.lock().unwrap().running = false;
        hub.shutdown();
    }

    #[test]
    fn recover_session_and_shutdown_handle_all_retained_states() {
        let dir = tempfile::tempdir().unwrap();
        let hub = open_elf_hub(dir.path(), &chat_manifest(), Vec::new());
        let db = hub.database();
        let identity = ModelIdentity {
            profile: "default".into(),
            model: None,
        };

        let make_session = |name: &str| {
            hub.create_session(CreateSessionRequest {
                title: Some(name.into()),
                ..Default::default()
            })
            .unwrap()
        };

        // Missing reply error.
        let s_missing = make_session("Missing");
        assert!(matches!(
            hub.recover_session(
                &s_missing.id,
                RecoveryRequest {
                    action: RecoveryAction::Save,
                    expected_revision: None,
                },
            ),
            Err(ChatHubError::MissingReply)
        ));

        // 1. Ready + Save (succeeded)
        let s1 = make_session("ReadySaveOk");
        let t1 = db.begin_turn(&s1.id, "p1", identity.clone(), None).unwrap();
        let res1 = ConversationResult::assistant("saved reply");
        let summary1 =
            retained_summary_from_result(&t1.invocation, &res1, true, None, Vec::new()).unwrap();
        hub.slot_for(&s1.id).state.lock().unwrap().retained = Some(RetainedState {
            invocation: t1.invocation.clone(),
            inner: RetainedInner::Ready(UncommittedCompletion {
                database_path: db.path().to_path_buf(),
                completion: mf_chat::Completion {
                    invocation: t1.invocation,
                    result: res1,
                },
            }),
            summary: summary1,
        });
        let snap1 = hub
            .recover_session(
                &s1.id,
                RecoveryRequest {
                    action: RecoveryAction::Save,
                    expected_revision: None,
                },
            )
            .unwrap();
        assert_eq!(snap1.phase, SessionPhase::Succeeded);

        // 2. Ready + Save (business failed result)
        let s2 = make_session("ReadySaveFailed");
        let t2 = db.begin_turn(&s2.id, "p2", identity.clone(), None).unwrap();
        let res2 = ConversationResult {
            status: "failed".into(),
            update: MessageUpdate::Append { messages: vec![] },
            usages: vec![],
            error: Some("model failed".into()),
            title: None,
        };
        let summary2 =
            retained_summary_from_result(&t2.invocation, &res2, true, None, Vec::new()).unwrap();
        hub.slot_for(&s2.id).state.lock().unwrap().retained = Some(RetainedState {
            invocation: t2.invocation.clone(),
            inner: RetainedInner::Ready(UncommittedCompletion {
                database_path: db.path().to_path_buf(),
                completion: mf_chat::Completion {
                    invocation: t2.invocation,
                    result: res2,
                },
            }),
            summary: summary2,
        });
        let snap2 = hub
            .recover_session(
                &s2.id,
                RecoveryRequest {
                    action: RecoveryAction::Save,
                    expected_revision: None,
                },
            )
            .unwrap();
        assert_eq!(snap2.phase, SessionPhase::Failed);

        // 3. Ready + Discard -> Cancelled
        let s3 = make_session("ReadyDiscard");
        let t3 = db.begin_turn(&s3.id, "p3", identity.clone(), None).unwrap();
        let res3 = ConversationResult::assistant("discard me");
        let summary3 =
            retained_summary_from_result(&t3.invocation, &res3, true, None, Vec::new()).unwrap();
        hub.slot_for(&s3.id).state.lock().unwrap().retained = Some(RetainedState {
            invocation: t3.invocation.clone(),
            inner: RetainedInner::Ready(UncommittedCompletion {
                database_path: db.path().to_path_buf(),
                completion: mf_chat::Completion {
                    invocation: t3.invocation,
                    result: res3,
                },
            }),
            summary: summary3,
        });
        let snap3 = hub
            .recover_session(
                &s3.id,
                RecoveryRequest {
                    action: RecoveryAction::Discard,
                    expected_revision: None,
                },
            )
            .unwrap();
        assert_eq!(snap3.phase, SessionPhase::Cancelled);

        // 4. Exited with reply + Save -> Succeeded
        let s4 = make_session("ExitedSave");
        let t4 = db.begin_turn(&s4.id, "p4", identity.clone(), None).unwrap();
        let res4 = ConversationResult::assistant("from exit");
        let summary4 =
            retained_summary_from_result(&t4.invocation, &res4, true, None, Vec::new()).unwrap();
        hub.slot_for(&s4.id).state.lock().unwrap().retained = Some(RetainedState {
            invocation: t4.invocation,
            inner: RetainedInner::Exited(CapturedTurn {
                status: ExitStatus::from_raw(1 << 8),
                reason: TurnExit::Failed,
                stderr: "nonempty stderr".into(),
                capture_error: None,
                reply: Some(res4),
            }),
            summary: summary4,
        });
        let snap4 = hub
            .recover_session(
                &s4.id,
                RecoveryRequest {
                    action: RecoveryAction::Save,
                    expected_revision: None,
                },
            )
            .unwrap();
        assert_eq!(snap4.phase, SessionPhase::Succeeded);

        // 5. Exited without reply + empty stderr -> Failed
        let s5 = make_session("ExitedFailed");
        let t5 = db.begin_turn(&s5.id, "p5", identity.clone(), None).unwrap();
        hub.slot_for(&s5.id).state.lock().unwrap().retained = Some(RetainedState {
            invocation: t5.invocation.clone(),
            inner: RetainedInner::Exited(CapturedTurn {
                status: ExitStatus::from_raw(1 << 8),
                reason: TurnExit::Failed,
                stderr: String::new(),
                capture_error: None,
                reply: None,
            }),
            summary: RetainedSummary {
                invocation: invocation_dto(&t5.invocation),
                status: "failed".into(),
                messages: vec![],
                usages: vec![],
                footer: None,
                compaction: None,
                error: Some("err".into()),
                can_save: false,
                result: None,
                diagnostics: vec![],
            },
        });
        let snap5 = hub
            .recover_session(
                &s5.id,
                RecoveryRequest {
                    action: RecoveryAction::Discard,
                    expected_revision: None,
                },
            )
            .unwrap();
        assert_eq!(snap5.phase, SessionPhase::Failed);

        // 6. Exited with NotBegun invocation -> fallback Cancelled arm
        let s6 = make_session("ExitedNotBegun");
        let unbegun = Invocation::new(&s6.id);
        hub.slot_for(&s6.id).state.lock().unwrap().retained = Some(RetainedState {
            invocation: unbegun.clone(),
            inner: RetainedInner::Exited(CapturedTurn {
                status: ExitStatus::from_raw(1 << 8),
                reason: TurnExit::Failed,
                stderr: "never admitted".into(),
                capture_error: None,
                reply: None,
            }),
            summary: RetainedSummary {
                invocation: invocation_dto(&unbegun),
                status: "failed".into(),
                messages: vec![],
                usages: vec![],
                footer: None,
                compaction: None,
                error: None,
                can_save: false,
                result: None,
                diagnostics: vec![],
            },
        });
        let snap6 = hub
            .recover_session(
                &s6.id,
                RecoveryRequest {
                    action: RecoveryAction::Discard,
                    expected_revision: None,
                },
            )
            .unwrap();
        assert_eq!(snap6.phase, SessionPhase::Cancelled);

        // 7. Shutdown closes active steering and abandons remaining Ready + Exited retained states.
        let s7 = make_session("ShutdownReady");
        let t7 = db.begin_turn(&s7.id, "p7", identity.clone(), None).unwrap();
        let res7 = ConversationResult::assistant("abandoned on shutdown");
        let summary7 =
            retained_summary_from_result(&t7.invocation, &res7, true, None, Vec::new()).unwrap();
        let inbox = mf_chat::SteeringInbox::new(t7.invocation.clone());
        {
            let slot = hub.slot_for(&s7.id);
            let mut st = slot.state.lock().unwrap();
            st.steering = Some(inbox.clone());
            st.retained = Some(RetainedState {
                invocation: t7.invocation.clone(),
                inner: RetainedInner::Ready(UncommittedCompletion {
                    database_path: db.path().to_path_buf(),
                    completion: mf_chat::Completion {
                        invocation: t7.invocation.clone(),
                        result: res7,
                    },
                }),
                summary: summary7,
            });
        }

        let s8 = make_session("ShutdownExited");
        let t8 = db.begin_turn(&s8.id, "p8", identity, None).unwrap();
        hub.slot_for(&s8.id).state.lock().unwrap().retained = Some(RetainedState {
            invocation: t8.invocation.clone(),
            inner: RetainedInner::Exited(CapturedTurn {
                status: ExitStatus::from_raw(1 << 8),
                reason: TurnExit::Failed,
                stderr: "err".into(),
                capture_error: None,
                reply: None,
            }),
            summary: RetainedSummary {
                invocation: invocation_dto(&t8.invocation),
                status: "failed".into(),
                messages: vec![],
                usages: vec![],
                footer: None,
                compaction: None,
                error: None,
                can_save: false,
                result: None,
                diagnostics: vec![],
            },
        });

        hub.shutdown();
        hub.shutdown();
        assert!(inbox.submit("too late".into()).is_err());
        assert_eq!(db.turn(&t7.invocation.turn_id).unwrap().state, "cancelled");
        assert_eq!(db.turn(&t8.invocation.turn_id).unwrap().state, "cancelled");
    }

    #[test]
    fn live_runner_covers_queued_reload_retry_prelaunch_cancel_and_loop_errors() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("chat-runner");
        let gate = dir.path().join("gate");
        let gated_ok_script = format!(
            "{HOSTED_RUNNER}\n\
             while not Path({gate:?}).exists(): time.sleep(0.01)\n\
             emit({{'append': {{'status': 'succeeded', 'messages': [{{'role': 'assistant', 'content': 'ok'}}], 'usages': []}}}})\n\
             finish()\n"
        );
        write_runner(&exe, &chat_manifest(), &gated_ok_script);

        let hub = ChatHub::open(ChatHubConfig::new(
            exe.clone(),
            ChatOptions {
                database_path: dir.path().join("chat.sqlite"),
                profile: "default".into(),
                run: RunOptions::default(),
            },
        ))
        .unwrap();

        let s = hub
            .create_session(CreateSessionRequest {
                title: Some("Runner".into()),
                ..Default::default()
            })
            .unwrap();
        let (_, mut rx) = hub.subscribe_session(&s.id, None).unwrap();

        // A. Queued /reload followed by a queued follow-up prompt.
        hub.submit_turn(
            &s.id,
            SubmitTurnRequest {
                prompt: "turn 1".into(),
                expected_revision: None,
                queue_if_busy: false,
                client_id: None,
            },
        )
        .unwrap();
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Submitted { .. }));
        let rel = hub.reload(Some(&s.id)).unwrap();
        assert!(matches!(
            rel.disposition,
            ReloadDisposition::Queued { id: Some(_) }
        ));
        hub.queue_input(
            &s.id,
            QueueInputRequest {
                text: "after reload".into(),
                expected_revision: None,
                client_id: None,
            },
        )
        .unwrap();
        fs::write(&gate, "go").unwrap();
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::TurnFinished { .. }));
        wait_for_event(&mut rx, |e| {
            matches!(e, SessionEvent::NextTurnClaimed { .. })
        });
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::TurnFinished { .. }));
        assert_eq!(wait_idle(&hub, &s.id).phase, SessionPhase::Succeeded);
        let _ = fs::remove_file(&gate);

        // B. Queued /reload alone (no follow-up prompt) stops queue cleanly.
        hub.submit_turn(
            &s.id,
            SubmitTurnRequest {
                prompt: "turn before reload only".into(),
                expected_revision: None,
                queue_if_busy: false,
                client_id: None,
            },
        )
        .unwrap();
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Submitted { .. }));
        let rel2 = hub.reload(Some(&s.id)).unwrap();
        assert!(matches!(
            rel2.disposition,
            ReloadDisposition::Queued { id: Some(_) }
        ));
        fs::write(&gate, "go").unwrap();
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::TurnFinished { .. }));
        assert_eq!(wait_idle(&hub, &s.id).phase, SessionPhase::Succeeded);
        let _ = fs::remove_file(&gate);

        // C. Queued follow-ups fail admission when session is archived mid-turn -> UnsentReturned.
        hub.submit_turn(
            &s.id,
            SubmitTurnRequest {
                prompt: "turn before archive".into(),
                expected_revision: None,
                queue_if_busy: false,
                client_id: None,
            },
        )
        .unwrap();
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Submitted { .. }));
        hub.queue_input(
            &s.id,
            QueueInputRequest {
                text: "fail-admission".into(),
                expected_revision: None,
                client_id: Some("c1".into()),
            },
        )
        .unwrap();
        hub.queue_input(
            &s.id,
            QueueInputRequest {
                text: "still-queued".into(),
                expected_revision: None,
                client_id: Some("c2".into()),
            },
        )
        .unwrap();
        hub.database().archive_session(&s.id).unwrap();
        fs::write(&gate, "go").unwrap();
        wait_for_event(&mut rx, |e| {
            matches!(
                e,
                SessionEvent::TurnFinished {
                    phase: SessionPhase::Failed,
                    ..
                }
            )
        });
        let snap = wait_idle(&hub, &s.id);
        assert_eq!(snap.phase, SessionPhase::Failed);
        assert!(snap.returned.iter().any(|r| r.text == "fail-admission"));
        assert!(snap.returned.iter().any(|r| r.text == "still-queued"));
        hub.database().restore_session(&s.id).unwrap();

        // D. Pre-launch cancel inside execute_single_turn.
        let slot = hub.slot_for(&s.id);
        slot.state
            .lock()
            .unwrap()
            .cancel
            .store(true, Ordering::Release);
        let session_row = hub.database().session(&s.id).unwrap();
        let pre_err = hub
            .execute_single_turn(
                &slot,
                &session_row,
                &Invocation::new(&s.id),
                "cancelled before launch",
                None,
                false,
                Arc::new(AtomicBool::new(false)),
            )
            .expect_err("cancelled flag must fail before launch");
        assert!(matches!(pre_err, ChatHubError::Invalid { .. }));
        slot.state
            .lock()
            .unwrap()
            .cancel
            .store(false, Ordering::Release);

        // E. Runner exits 1 with stderr -> Failed, then retry_turn(turn_id: None) recovers.
        write_script(
            &exe,
            &format!(
                "{HOSTED_RUNNER}\nprint('runner failed stderr', file=sys.stderr)\nfinish()\nsys.exit(1)\n"
            ),
        );
        hub.submit_turn(
            &s.id,
            SubmitTurnRequest {
                prompt: "will fail".into(),
                expected_revision: None,
                queue_if_busy: false,
                client_id: None,
            },
        )
        .unwrap();
        wait_for_event(&mut rx, |e| {
            matches!(
                e,
                SessionEvent::TurnFinished {
                    phase: SessionPhase::Failed,
                    ..
                }
            )
        });
        assert_eq!(wait_idle(&hub, &s.id).phase, SessionPhase::Failed);

        write_script(
            &exe,
            &format!(
                "{HOSTED_RUNNER}\n\
                 emit({{'append': {{'status': 'succeeded', 'messages': [{{'role': 'assistant', 'content': 'retried ok'}}], 'usages': []}}}})\n\
                 finish()\n"
            ),
        );
        hub.retry_turn(&s.id, RetryTurnRequest::default()).unwrap();
        wait_for_event(&mut rx, |e| {
            matches!(
                e,
                SessionEvent::TurnFinished {
                    phase: SessionPhase::Succeeded,
                    ..
                }
            )
        });
        assert_eq!(wait_idle(&hub, &s.id).phase, SessionPhase::Succeeded);
        hub.shutdown();

        // F. Queued reload fails when executable disappears -> queued prompt returned cleanly.
        let fail_dir = tempfile::tempdir().unwrap();
        let exe_fail = fail_dir.path().join("chat-runner-fail");
        fs::copy(&exe, &exe_fail).unwrap();
        let _ = fs::remove_file(&gate);
        write_script(&exe, &gated_ok_script);

        let hub_fail = ChatHub::open(ChatHubConfig::new(
            exe_fail.clone(),
            ChatOptions {
                database_path: fail_dir.path().join("chat.sqlite"),
                profile: "default".into(),
                run: RunOptions::default(),
            },
        ))
        .unwrap();
        let sf = hub_fail
            .create_session(CreateSessionRequest {
                title: Some("ReloadFail".into()),
                ..Default::default()
            })
            .unwrap();
        let (_, mut rx_f) = hub_fail.subscribe_session(&sf.id, None).unwrap();
        hub_fail
            .submit_turn(
                &sf.id,
                SubmitTurnRequest {
                    prompt: "before broken reload".into(),
                    expected_revision: None,
                    queue_if_busy: false,
                    client_id: None,
                },
            )
            .unwrap();
        wait_for_event(&mut rx_f, |e| matches!(e, SessionEvent::Submitted { .. }));
        hub_fail.reload(Some(&sf.id)).unwrap();
        hub_fail
            .queue_input(
                &sf.id,
                QueueInputRequest {
                    text: "returned-after-failed-reload".into(),
                    expected_revision: None,
                    client_id: None,
                },
            )
            .unwrap();
        fs::remove_file(&exe_fail).unwrap();
        fs::write(&gate, "go").unwrap();
        let snap_f = wait_idle(&hub_fail, &sf.id);
        assert!(
            snap_f
                .returned
                .iter()
                .any(|r| r.text == "returned-after-failed-reload")
        );
        hub_fail.shutdown();
    }

    #[test]
    fn streaming_runner_covers_previews_batching_protocol_errors_signals_and_db_failures() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let offline_dir = dir.path().join("offline");
        fs::create_dir_all(&state_dir).unwrap();
        let db_path = state_dir.join("chat.sqlite");
        let exe = dir.path().join("live-runner");
        let gate = dir.path().join("gate");

        // A. 35 deltas (batch flush at 32) + valid append + stderr + exit 1 -> Uncommitted + seal.
        let batch_and_exit1 = format!(
            "{HOSTED_RUNNER}\n\
             chunk = b''.join((json.dumps({{'output': {{'answer': {{'model_call_id': 'c1', 'text': 'x'}}}}}}).encode() + b'\\n') for _ in range(35))\n\
             sock.sendall(chunk)\n\
             emit({{'append': {{'status': 'succeeded', 'messages': [{{'role': 'assistant', 'content': 'complete'}}], 'usages': []}}}})\n\
             finish()\n\
             print('late stderr', file=sys.stderr)\n\
             sys.exit(1)\n"
        );
        write_runner(&exe, &live_manifest(), &batch_and_exit1);

        let hub = ChatHub::open(ChatHubConfig::new(
            exe.clone(),
            ChatOptions {
                database_path: db_path.clone(),
                profile: "default".into(),
                run: RunOptions::default(),
            },
        ))
        .unwrap();
        let s = hub
            .create_session(CreateSessionRequest {
                title: Some("Streaming".into()),
                ..Default::default()
            })
            .unwrap();
        let (_, mut rx) = hub.subscribe_session(&s.id, None).unwrap();

        hub.submit_turn(
            &s.id,
            SubmitTurnRequest {
                prompt: "batch test".into(),
                expected_revision: None,
                queue_if_busy: false,
                client_id: None,
            },
        )
        .unwrap();
        wait_for_event(&mut rx, |e| {
            matches!(
                e,
                SessionEvent::TurnFinished {
                    phase: SessionPhase::Unsaved,
                    ..
                }
            )
        });
        assert_eq!(wait_idle(&hub, &s.id).phase, SessionPhase::Unsaved);
        let saved = hub
            .recover_session(
                &s.id,
                RecoveryRequest {
                    action: RecoveryAction::Save,
                    expected_revision: None,
                },
            )
            .unwrap();
        assert_eq!(saved.phase, SessionPhase::Succeeded);

        // B. Preview cancellation inside preview consumer closure.
        write_script(
            &exe,
            &format!(
                "{HOSTED_RUNNER}\nfor i in range(400):\n    try:\n        emit({{'answer': {{'model_call_id': 'c2', 'text': 'p'}}}})\n    except OSError:\n        break\n    time.sleep(0.01)\n"
            ),
        );
        hub.submit_turn(
            &s.id,
            SubmitTurnRequest {
                prompt: "cancel preview".into(),
                expected_revision: None,
                queue_if_busy: false,
                client_id: None,
            },
        )
        .unwrap();
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::PreviewDelta { .. }));
        hub.cancel_session(&s.id).unwrap();
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::TurnFinished { .. }));
        assert_eq!(wait_idle(&hub, &s.id).phase, SessionPhase::Cancelled);

        // C. Protocol failure during streaming decoder.accept -> flushes batch & sets protocol_failure.
        write_script(
            &exe,
            &format!(
                "{HOSTED_RUNNER}\n\
                 emit({{'answer': {{'model_call_id': 'c3', 'text': 'ok'}}}})\n\
                 emit({{'answer': 'not-an-object'}})\n\
                 finish()\n"
            ),
        );
        hub.submit_turn(
            &s.id,
            SubmitTurnRequest {
                prompt: "protocol error".into(),
                expected_revision: None,
                queue_if_busy: false,
                client_id: None,
            },
        )
        .unwrap();
        wait_for_event(&mut rx, |e| {
            matches!(
                e,
                SessionEvent::TurnFinished {
                    phase: SessionPhase::Failed,
                    ..
                }
            )
        });
        assert_eq!(wait_idle(&hub, &s.id).phase, SessionPhase::Failed);

        // D. Process killed by SIGKILL after emitting valid reply -> TurnExit::Interrupted.
        write_script(
            &exe,
            &format!(
                "{HOSTED_RUNNER}\n\
                 emit({{'append': {{'status': 'succeeded', 'messages': [{{'role': 'assistant', 'content': 'before sigkill'}}], 'usages': []}}}})\n\
                 finish()\n\
                 os.kill(os.getpid(), signal.SIGKILL)\n"
            ),
        );
        hub.submit_turn(
            &s.id,
            SubmitTurnRequest {
                prompt: "sigkill test".into(),
                expected_revision: None,
                queue_if_busy: false,
                client_id: None,
            },
        )
        .unwrap();
        wait_for_event(&mut rx, |e| {
            matches!(
                e,
                SessionEvent::TurnFinished {
                    phase: SessionPhase::Unsaved,
                    ..
                }
            )
        });
        assert_eq!(wait_idle(&hub, &s.id).phase, SessionPhase::Unsaved);
        let discarded = hub
            .recover_session(
                &s.id,
                RecoveryRequest {
                    action: RecoveryAction::Discard,
                    expected_revision: None,
                },
            )
            .unwrap();
        assert_eq!(discarded.phase, SessionPhase::Cancelled);

        // E1. SQLite trigger fails reconciliation without reply -> RetainedInner::Exited.
        let _ = fs::remove_file(&gate);
        write_script(
            &exe,
            &format!(
                "{HOSTED_RUNNER}\nwhile not Path({gate:?}).exists(): time.sleep(0.01)\nprint('fatal err', file=sys.stderr)\nfinish()\nsys.exit(1)\n"
            ),
        );
        hub.submit_turn(
            &s.id,
            SubmitTurnRequest {
                prompt: "trigger fail no reply".into(),
                expected_revision: None,
                queue_if_busy: false,
                client_id: None,
            },
        )
        .unwrap();
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Submitted { .. }));
        {
            let mut conn = SqliteConnection::establish(db_path.to_str().unwrap()).unwrap();
            conn.batch_execute(
                "PRAGMA busy_timeout = 5000;\
                 CREATE TRIGGER fail_turn_write BEFORE UPDATE ON turns \
                 BEGIN SELECT RAISE(ABORT, 'simulated write failure'); END;",
            )
            .unwrap();
        }
        fs::write(&gate, "go").unwrap();
        wait_for_event(&mut rx, |e| {
            matches!(
                e,
                SessionEvent::TurnFinished {
                    phase: SessionPhase::Failed,
                    retained: Some(_),
                    ..
                }
            )
        });
        let failed_retained = wait_idle(&hub, &s.id);
        assert!(
            failed_retained
                .retained
                .as_ref()
                .is_some_and(|r| !r.can_save)
        );
        {
            let mut conn = SqliteConnection::establish(db_path.to_str().unwrap()).unwrap();
            conn.batch_execute("PRAGMA busy_timeout = 5000; DROP TRIGGER fail_turn_write;")
                .unwrap();
        }
        let recovered_failed = hub
            .recover_session(
                &s.id,
                RecoveryRequest {
                    action: RecoveryAction::Discard,
                    expected_revision: None,
                },
            )
            .unwrap();
        assert_eq!(recovered_failed.phase, SessionPhase::Failed);

        // E2. DB moved offline while runner completes -> hits Err(error) with captured reply.
        let _ = fs::remove_file(&gate);
        write_script(
            &exe,
            &format!(
                "{HOSTED_RUNNER}\n\
                 while not Path({gate:?}).exists(): time.sleep(0.01)\n\
                 emit({{'append': {{'status': 'succeeded', 'messages': [{{'role': 'assistant', 'content': 'captured reply'}}], 'usages': []}}}})\n\
                 finish()\n"
            ),
        );
        hub.submit_turn(
            &s.id,
            SubmitTurnRequest {
                prompt: "offline db with reply".into(),
                expected_revision: None,
                queue_if_busy: false,
                client_id: None,
            },
        )
        .unwrap();
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Submitted { .. }));
        fs::rename(&state_dir, &offline_dir).unwrap();
        fs::write(&state_dir, "unavailable").unwrap();
        fs::write(&gate, "go").unwrap();
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::TurnFinished { .. }));
        fs::remove_file(&state_dir).unwrap();
        fs::rename(&offline_dir, &state_dir).unwrap();
        let _ = wait_idle(&hub, &s.id);

        // F. ServerExternalBackend::invoke directly with preview=None and pre-cancelled context.
        write_script(
            &exe,
            &format!(
                "{HOSTED_RUNNER}\n\
                 emit({{'answer': {{'model_call_id': 'c4', 'text': 'ignored preview'}}}})\n\
                 emit({{'append': {{'status': 'succeeded', 'messages': [{{'role': 'assistant', 'content': 'direct invoke'}}], 'usages': []}}}})\n\
                 finish()\n"
            ),
        );
        let (launch, description_json) = {
            let rt = hub.runtime.read().unwrap();
            (Arc::clone(&rt.launch), rt.description_json.clone())
        };
        let obs_run_id = RunId::new();
        let backend = ServerExternalBackend {
            launch: Arc::clone(&launch),
            parameters: WorkflowArguments::default(),
            cancellation: StreamCancellation::default(),
            closed: Arc::new(AtomicBool::new(false)),
            cancel: Arc::new(AtomicBool::new(false)),
            slot: hub.slot_for(&s.id),
            obs_run_id,
            obs_buffer: ObservationBuffer::new(
                ObservationTarget::Session {
                    session_id: s.id.clone(),
                },
                obs_run_id.to_string(),
                launch.runner.description().workflow_id.to_string(),
                description_json,
                DEFAULT_MAX_OBSERVATION_BYTES,
            ),
            draft_writer: Arc::new(Mutex::new(None)),
            captured: Arc::new(Mutex::new(None)),
            actor_hub: None,
        };
        let req = mf_chat::ConversationInputs {
            messages: vec![ChatMessage::User {
                content: "hello".into(),
                metadata: None,
            }],
            context: None,
        };
        let args = launch
            .contract
            .arguments(req.clone(), &WorkflowArguments::default())
            .unwrap();
        let mut ctx = mf_runtime::ExecutionContext::default();
        ctx.set_workflow_arguments(args.clone());
        let direct = backend
            .invoke(&Invocation::new(&s.id), req.clone(), &mut ctx, None, None)
            .unwrap();
        assert_eq!(direct.final_text(), Some("direct invoke"));
        assert!(!backend.supports_tool_confirmation());

        let pre_cancelled = StreamCancellation::default();
        pre_cancelled.cancel(
            mf_runtime::StreamExecutionSnafu {
                message: "already cancelled",
            }
            .build(),
        );
        let mut cancelled_ctx = mf_runtime::ExecutionContext::default();
        cancelled_ctx.set_workflow_arguments(args);
        cancelled_ctx.set_cancellation(pre_cancelled);
        let cancel_err = backend
            .invoke(&Invocation::new(&s.id), req, &mut cancelled_ctx, None, None)
            .unwrap_err();
        assert!(matches!(
            cancel_err,
            ChatError::Backend {
                outcome: TurnExit::Cancelled,
                ..
            }
        ));

        hub.shutdown();
    }

    #[test]
    fn tool_confirmation_on_change_broadcasts_session_events() {
        let dir = tempfile::tempdir().unwrap();
        let gate = dir.path().join("confirm.gate");
        let exe = dir.path().join("confirm-runner");
        let child_graph = CompiledGraph {
            definition: serde_json::from_value(json!({
                "version": "2026-10-03",
                "dependencies": {},
                "nodes": [],
                "outputs": []
            }))
            .unwrap(),
            execution_order: Vec::new(),
            relations: mf_runtime::GraphRelations {
                host: Some("callback:tool_confirmation".into()),
                ..Default::default()
            },
            children: Default::default(),
        };
        let mut manifest = WorkflowManifest::from_graph(
            &CompiledGraph {
                definition: serde_json::from_value(json!({
                    "version": "2026-10-03",
                    "dependencies": {},
                    "nodes": [
                        {"id": "params", "kind": "builtin.identity", "config": {}},
                        {"id": "start", "kind": "builtin.llm", "config": {"model": "fixture-model"}}
                    ],
                    "outputs": [{"name": "append", "node": "start", "port": "append"}]
                }))
                .unwrap(),
                execution_order: vec!["params".into(), "start".into()],
                relations: Default::default(),
                children: BTreeMap::from([(
                    "start".into(),
                    BTreeMap::from([("confirm".into(), child_graph)]),
                )]),
            },
            serde_json::from_value(json!({
                "inputs": {
                    "start": {
                        "messages": {
                            "type": ValueType::List(Box::new(ValueType::Object)),
                            "required": true
                        }
                    },
                    "params": {}
                },
                "stdin": {}
            }))
            .unwrap(),
        )
        .unwrap();
        manifest.descriptor.description.execution =
            Some(mf_telemetry::description::ExecutionDescription {
                mode: mf_telemetry::description::ExecutionMode::Stream,
            });
        write_runner(
            &exe,
            &manifest,
            &format!(
                "{HOSTED_RUNNER}\n\
                 while not Path({gate:?}).exists(): time.sleep(0.01)\n\
                 emit({{'append': {{'status': 'succeeded', 'messages': [{{'role': 'assistant', 'content': 'done'}}], 'usages': []}}}})\n\
                 finish()\n"
            ),
        );
        let hub = ChatHub::open(ChatHubConfig::new(
            exe,
            ChatOptions {
                database_path: dir.path().join("chat.sqlite"),
                profile: "default".into(),
                run: RunOptions::default(),
            },
        ))
        .unwrap();
        assert!(hub.server_info().chat.unwrap().supports_tool_confirmation);
        let session = hub.create_session(CreateSessionRequest::default()).unwrap();
        let (_snap, mut rx) = hub.subscribe_session(&session.id, None).unwrap();
        hub.submit_turn(
            &session.id,
            SubmitTurnRequest {
                prompt: "confirm me".into(),
                expected_revision: None,
                queue_if_busy: false,
                client_id: None,
            },
        )
        .unwrap();
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::Submitted { .. }));

        let inbox = loop {
            let slot = hub.slot_for(&session.id);
            let maybe = slot.state.lock().unwrap().confirmation.clone();
            if let Some(inbox) = maybe {
                break inbox;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let cb = inbox.callback();
        let args = WorkflowArguments::try_from(json!({
            "params.tool_call_id": "call-live",
            "params.tool_name": "bash",
            "params.arguments": {"command": "ls"},
            "params.decision": "ask_user",
            "params.risk_level": "medium",
            "params.user_authorization": "implied",
            "params.rationale": "Needs confirmation."
        }))
        .unwrap();
        let handle = std::thread::spawn(move || {
            cb.call(&args, &StreamCancellation::default())
                .unwrap()
                .delivered()
        });
        wait_for_event(&mut rx, |e| {
            matches!(
                e,
                SessionEvent::ToolConfirmationsUpdated { confirmations } if confirmations.len() == 1
            )
        });
        let pending_id = inbox.pending()[0].id.clone();
        hub.respond_tool_confirmation(
            &session.id,
            &pending_id,
            RespondToolConfirmationRequest {
                approved: true,
                reason: "ok".into(),
                expected_revision: None,
                client_id: None,
            },
        )
        .unwrap();
        let outputs = handle.join().unwrap();
        assert_eq!(outputs["approved"], json!(true));
        fs::write(&gate, "go").unwrap();
        wait_for_event(&mut rx, |e| matches!(e, SessionEvent::TurnFinished { .. }));
        hub.shutdown();
    }

    #[test]
    fn delete_session_rejects_busy_and_broadcasts_global_event() {
        let dir = tempfile::tempdir().unwrap();
        let hub = open_elf_hub(dir.path(), &chat_manifest(), Vec::new());
        let mut global_rx = hub.subscribe_global();

        let created = hub
            .create_session(CreateSessionRequest {
                title: Some("Disposable".into()),
                ..Default::default()
            })
            .unwrap();

        // Mark slot running -> delete_session rejects with Busy (409 Conflict).
        let slot = hub.slot_for(&created.id);
        slot.state.lock().unwrap().running = true;
        let busy_err = hub.delete_session(&created.id).unwrap_err();
        let (status, reply) = busy_err.to_reply();
        assert_eq!(status, axum::http::StatusCode::CONFLICT);
        assert_eq!(reply.code, ErrorCode::Busy);
        slot.state.lock().unwrap().running = false;

        // Also check ChatError::SessionBusy maps to 409 Conflict / ErrorCode::Busy.
        let (db_busy_status, db_busy_reply) = ChatHubError::Domain {
            source: ChatError::SessionBusy {
                id: created.id.clone(),
            },
        }
        .to_reply();
        assert_eq!(db_busy_status, axum::http::StatusCode::CONFLICT);
        assert_eq!(db_busy_reply.code, ErrorCode::Busy);

        // Idle delete succeeds, cleans slot, and emits GlobalEvent::SessionDeleted.
        let deleted = hub.delete_session(&created.id).unwrap();
        assert_eq!(deleted.id, created.id);
        assert!(deleted.removed);
        assert_eq!(deleted.title.as_deref(), Some("Disposable"));
        assert!(!hub.sessions.lock().unwrap().contains_key(&created.id));

        let mut saw_deleted = false;
        while let Ok(msg) = global_rx.try_recv() {
            if matches!(
                msg,
                WsServerMessage::GlobalEvent {
                    event: GlobalEvent::SessionDeleted { id, flow: None }
                } if id == created.id
            ) {
                saw_deleted = true;
                break;
            }
        }
        assert!(saw_deleted, "expected GlobalEvent::SessionDeleted");
        assert!(matches!(
            hub.delete_session(&created.id),
            Err(ChatHubError::Domain {
                source: ChatError::SessionMissing { .. }
            })
        ));

        hub.shutdown();
    }
}
