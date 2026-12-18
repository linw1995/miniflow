//! Multi-client, multi-session Chat Service hub hosted inside `mf-cli`.

use crate::server::observation::{DEFAULT_MAX_OBSERVATION_BYTES, ObservationBuffer};
use mf_chat::{
    AgentCallFrame, AgentRunSummary, CallUsage, ChatDatabase, ChatError, ConversationResult,
    Invocation, ModelIdentity, ModelSelection, NextTurnQueue, PendingMessageId, PreviewDelta,
    Session, ToolExecution, ToolExecutionMetrics, ToolExecutionPhase, UncommittedCompletion,
    contract::{CompletionState, ReconciledCompletion, TurnExit},
    display::{self, CompactionStatus, DraftWriter, UserPlacement},
    performance::{CallSummary, FULL_FOOTER_COLUMNS},
};
use mf_protocol::{
    DEFAULT_INLINE_TEXT_BYTES, ErrorCode, ErrorReply, GlobalEvent, MAX_INPUT_BYTES,
    ObservationStream, ObservationTarget, PROTOCOL_VERSION, ReloadDisposition, ReloadReply,
    ServerInfo, ServerMode, WsServerMessage,
    chat::{
        AgentCallFrameDto, AgentRunMessageDto, AgentRunPageReply, AgentRunSummaryDto,
        ChatServerInfo, CompactionStatusDto, CreateSessionRequest, DisplayMessageDto,
        DisplayPageReply, DisplayRecordDto, DisplayToolDto, InvocationInfo, LivePreviewSnapshot,
        LiveSubAgentRunDto, MessageBodyReply, ModelInfoDto, ModelsListReply, PendingEntry,
        PreviewSegmentDto, QueueInputReply, QueueInputRequest, RecoveryAction, RecoveryRequest,
        RetainedSummary, RetryTurnRequest, ReturnedInput, ReturnedInputKind, SelectModelReply,
        SelectModelRequest, SessionEvent, SessionEventEnvelope, SessionInfo, SessionListReply,
        SessionPhase, SessionSnapshot, SteerInputReply, SteerInputRequest, SubmitTurnReply,
        SubmitTurnRequest, TextPayload, ToolCallPreviewDto, ToolExecutionDto,
        ToolExecutionPhaseDto, TurnFooter, UpdateSessionRequest, UserPlacementDto, WithdrawReply,
        WithdrawRequest,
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
            Self::Busy => (StatusCode::CONFLICT, ErrorCode::Busy),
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
}

impl ChatHubConfig {
    pub fn new(executable: PathBuf, options: ChatOptions) -> Self {
        Self {
            executable,
            options,
            max_active_sessions: DEFAULT_MAX_ACTIVE_SESSIONS,
            max_observation_bytes: DEFAULT_MAX_OBSERVATION_BYTES,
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
                    existing.total_bytes = existing.text.len();
                } else {
                    let len = delta.text.len();
                    self.segments.push(PreviewSegmentDto {
                        model_call_id: delta.model_call_id.clone(),
                        tool: None,
                        text: delta.text.clone(),
                        truncated: false,
                        total_bytes: len,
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
                    existing.total_bytes = existing.text.len();
                } else {
                    let len = delta.arguments.len();
                    self.segments.push(PreviewSegmentDto {
                        model_call_id: delta.model_call_id.clone(),
                        tool: Some(ToolCallPreviewDto {
                            index: delta.index,
                            id: delta.id.clone(),
                            name: delta.name.clone(),
                            output: false,
                        }),
                        text: delta.arguments.clone(),
                        truncated: false,
                        total_bytes: len,
                    });
                }
            }
            PreviewDelta::ToolOutput { delta } => {
                let len = delta.value.len();
                if let Some(existing) = self.segments.iter_mut().rev().find(|s| {
                    s.model_call_id == delta.context.model_call_id
                        && s.tool.as_ref().is_some_and(|t| {
                            t.output && t.id.as_deref() == Some(delta.context.tool_call_id.as_str())
                        })
                }) {
                    existing.text.clone_from(&delta.value);
                    existing.total_bytes = len;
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
                        truncated: false,
                        total_bytes: len,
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
    fn new(session_id: String) -> Self {
        let (tx, _) = broadcast::channel(SESSION_BROADCAST_CAPACITY);
        let (obs_tx, _) = broadcast::channel(16);
        Self {
            session_id,
            state: Mutex::new(SessionRuntimeState::default()),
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
            let _ = self.global_tx.send(WsServerMessage::GlobalEvent {
                event: GlobalEvent::ModelSelected {
                    model: update.model,
                    context_window: update.context_window,
                    automatic: true,
                    warning: update.warning,
                },
            });
        } else {
            let model = self.model_selection.lock().unwrap().display_model();
            if let Some(model) = model
                && let Some(window) = self
                    .model_selection
                    .lock()
                    .unwrap()
                    .probe_context_window(&model)
                && !self.closed.load(Ordering::Acquire)
            {
                {
                    let mut rt = self.runtime.write().unwrap();
                    if rt.active_model.as_deref() == Some(model.as_str()) {
                        rt.active_context_window = Some(window);
                    }
                }
                let _ = self.global_tx.send(WsServerMessage::GlobalEvent {
                    event: GlobalEvent::ContextWindowUpdated {
                        model,
                        context_window: Some(window),
                    },
                });
            }
        }
    }

    fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn database(&self) -> &Arc<ChatDatabase> {
        &self.database
    }

    pub fn subscribe_global(&self) -> broadcast::Receiver<WsServerMessage> {
        self.global_tx.subscribe()
    }

    pub fn server_info(&self) -> ServerInfo {
        let rt = self.runtime.read().unwrap();
        let supports_model_selection = self
            .model_selection
            .lock()
            .unwrap()
            .supports_model_selection();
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
                supports_model_selection,
                active_model: rt.active_model.clone(),
                active_context_window: rt.active_context_window,
                loading_default_model: rt.loading_default_model,
            }),
        }
    }

    fn slot_for(&self, session_id: &str) -> Arc<SessionSlot> {
        let mut sessions = self.sessions.lock().unwrap();
        Arc::clone(
            sessions
                .entry(session_id.to_owned())
                .or_insert_with(|| Arc::new(SessionSlot::new(session_id.to_owned()))),
        )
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

    pub fn message_body(
        &self,
        session_id: &str,
        message_id: &str,
        argument: Option<usize>,
    ) -> Result<MessageBodyReply, ChatHubError> {
        let text = self
            .database
            .message_body(session_id, message_id, argument)?;
        Ok(MessageBodyReply { text })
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
                let payload = TextPayload::bounded(text, DEFAULT_INLINE_TEXT_BYTES);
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
                    text: payload.text,
                    truncated: payload.truncated,
                    total_bytes: payload.total_bytes,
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
        let _ = self.global_tx.send(WsServerMessage::GlobalEvent {
            event: GlobalEvent::ModelSelected {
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
                    if let Some(window) = hub
                        .model_selection
                        .lock()
                        .unwrap()
                        .probe_context_window(&model)
                        && !hub.closed.load(Ordering::Acquire)
                    {
                        {
                            let mut rt = hub.runtime.write().unwrap();
                            if rt.active_model.as_deref() == Some(model.as_str()) {
                                rt.active_context_window = Some(window);
                            }
                        }
                        let _ = hub.global_tx.send(WsServerMessage::GlobalEvent {
                            event: GlobalEvent::ContextWindowUpdated {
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

    pub fn cancel_session(&self, session_id: &str) -> Result<SessionSnapshot, ChatHubError> {
        let session = self.database.session(session_id)?;
        let slot = self.slot_for(session_id);
        let mut state = slot.state.lock().unwrap();
        if state.running {
            state.cancel.store(true, Ordering::Release);
            state.phase = SessionPhase::Stopping;
            if let Some(inbox) = &state.steering {
                inbox.close();
            }
            state.revision = state.revision.saturating_add(1);
        }
        self.model_selection
            .lock()
            .unwrap()
            .cancellation()
            .cancel_active();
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
        let _ = self.global_tx.send(WsServerMessage::GlobalEvent {
            event: GlobalEvent::WorkflowReloaded {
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
        {
            let mut state = slot.state.lock().unwrap();
            state.steering = inbox.clone();
            state.steering_entries.clear();
        }

        let obs_run_id = RunId::new();
        let obs_buffer = ObservationBuffer::new(
            ObservationTarget::Session {
                session_id: session.id.clone(),
            },
            obs_run_id.to_string(),
            launch.runner.description().workflow_id.to_string(),
            description_json,
            self.config.max_observation_bytes,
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

        // Return any unclaimed steering messages.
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
        {
            let sessions = self.sessions.lock().unwrap();
            for slot in sessions.values() {
                let state = slot.state.lock().unwrap();
                state.cancel.store(true, Ordering::Release);
                if let Some(inbox) = &state.steering {
                    inbox.close();
                }
            }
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
        let execution = RunnerInvocation {
            runner: &self.launch.runner,
            arguments: context.workflow_arguments(),
            verbose: self.launch.options.run.verbose,
            snapshots: true,
            host_io: Some(context.portals()),
            callbacks,
        }
        .run_batches_with_tap(
            context.cancellation(),
            Some(self.obs_run_id),
            Some(self.obs_buffer.tap()),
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
    let payload = TextPayload::bounded(text, DEFAULT_INLINE_TEXT_BYTES);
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
        text: payload.text,
        truncated: payload.truncated,
        total_bytes: payload.total_bytes,
    })
}

fn display_message_dto(msg: &display::Message) -> Result<DisplayMessageDto, ChatHubError> {
    Ok(match msg {
        display::Message::User { content, placement } => DisplayMessageDto::User {
            content: TextPayload::bounded(content.load()?, DEFAULT_INLINE_TEXT_BYTES),
            placement: placement_dto(*placement),
        },
        display::Message::System(content) => DisplayMessageDto::System {
            content: TextPayload::bounded(content.load()?, DEFAULT_INLINE_TEXT_BYTES),
        },
        display::Message::Assistant { content, tools } => {
            let mut out_tools = Vec::with_capacity(tools.len());
            for tool in tools {
                out_tools.push(DisplayToolDto {
                    id: tool.id.clone(),
                    name: tool.name.clone(),
                    arguments: TextPayload::bounded(
                        tool.arguments.load()?,
                        DEFAULT_INLINE_TEXT_BYTES,
                    ),
                });
            }
            DisplayMessageDto::Assistant {
                content: TextPayload::bounded(content.load()?, DEFAULT_INLINE_TEXT_BYTES),
                tools: out_tools,
            }
        }
        display::Message::ToolResult { id, content, bytes } => DisplayMessageDto::ToolResult {
            id: id.clone(),
            content: TextPayload::bounded(content.load()?, DEFAULT_INLINE_TEXT_BYTES),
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

#[allow(dead_code)]
fn tool_execution_dto(id: String, exec: &ToolExecution) -> ToolExecutionDto {
    ToolExecutionDto {
        id,
        name: exec.name.clone(),
        phase: match exec.phase {
            Some(ToolExecutionPhase::Running) | None => ToolExecutionPhaseDto::Running,
            Some(ToolExecutionPhase::Succeeded) => ToolExecutionPhaseDto::Succeeded,
            Some(ToolExecutionPhase::Failed) => ToolExecutionPhaseDto::Failed,
            Some(ToolExecutionPhase::Interrupted) => ToolExecutionPhaseDto::Interrupted,
        },
        elapsed_ms: exec.duration_ns.unwrap_or(0) / 1_000_000,
    }
}
