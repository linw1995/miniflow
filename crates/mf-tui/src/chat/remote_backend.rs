//! Remote HTTP + WebSocket backend for `mf-tui`'s `ChatController`.
//!
//! Used for BOTH `mf run <exe> --chat` (attached to an embedded local `mf-cli` server)
//! and `mf attach <addr>` (attached to a remote or local daemon).

use super::{
    ChatCommand, ChatEvent, ChatRunError, LivePreview, LiveSubAgentRun, ReloadDisposition,
};
use crate::{
    receiver::ObservationReader,
    remote::{AttachMode, ConnectionState, HttpClient, RemoteConfig, RemoteEvent, WsClientHandle},
    run::LocalObservation,
};
use mf_chat::{
    AgentCallFrame, AgentRunDraft, AgentRunPage, AgentRunRecord, AgentRunSummary, CallUsage,
    ChatError, ChatMessage, Invocation, ModelInfo, PreviewDelta, Session, SessionPage,
    display::{
        self, CompactionStatus, Fragments, PreviewSegment, Text, ToolCallPreview, UserPlacement,
    },
};
use mf_protocol::{
    GlobalEvent, ObservationFrameKind, ObservationStream, ObservationTarget,
    ReloadDisposition as WireReloadDisposition, ServerInfo, WsServerMessage,
    chat::{
        AgentRunMessageDto, AgentRunPageReply, AgentRunSummaryDto, CompactionStatusDto,
        CreateSessionRequest, DisplayMessageDto, DisplayPageReply, DisplayRecordDto,
        InvocationInfo, LivePreviewSnapshot, LiveSubAgentRunDto, PendingEntry, PreviewSegmentDto,
        QueueInputRequest, RecoveryAction, RecoveryRequest, RespondToolConfirmationRequest,
        RetryTurnRequest, ReturnedInput, ReturnedInputKind, SelectModelRequest, SessionEvent,
        SessionInfo, SessionSnapshot, SteerInputRequest, SubmitTurnReply, SubmitTurnRequest,
        ToolConfirmationDto, UserPlacementDto, WithdrawRequest,
    },
    schedules::UpdateScheduleRequest,
};
use mf_telemetry::{description::WorkflowDescription, identity::RunId};
use std::{
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

struct RemoteShared {
    runtime: Arc<tokio::runtime::Runtime>,
    http: HttpClient,
    ws: WsClientHandle,
    mode: AttachMode,
    endpoint_label: String,
    flow_name: Option<String>,
    observe: bool,
    client_id: String,
    active_session: Mutex<Option<String>>,
    active_invocation: Mutex<Option<Invocation>>,
    busy: AtomicBool,
    closed: AtomicBool,
    supports_steering: AtomicBool,
    supports_model_selection: AtomicBool,
    connection: Mutex<ConnectionState>,
    followups: Mutex<Vec<PendingEntry>>,
    steering: Mutex<Vec<PendingEntry>>,
    pending_confirmations: Mutex<Vec<ToolConfirmationDto>>,
    description: Mutex<WorkflowDescription>,
    preview: Mutex<ClientPreview>,
    observation: Mutex<Option<(String, LocalObservation)>>,
    fragments: Mutex<Option<Fragments>>,
    events_tx: Sender<ChatEvent>,
}

/// Client-side preview builder backed by local temporary `Fragments` (zero server SQLite access).
#[derive(Default)]
struct ClientPreview {
    frame: LivePreview,
    fragments: Option<Fragments>,
}

impl ClientPreview {
    fn reset(&mut self, invocation: Option<Invocation>) {
        self.fragments = Fragments::open().ok();
        let revision = self.frame.revision.saturating_add(1);
        self.frame = LivePreview {
            invocation,
            revision,
            ..Default::default()
        };
    }

    fn text_handle(&mut self, value: &str) -> Text {
        if let Some(store) = &self.fragments
            && let Ok(handle) = store.append(&Text::default(), value)
        {
            return handle;
        }
        Text::inline(value.to_owned())
    }

    fn append_text(&mut self, prefix: &Text, fragment: &str) -> Text {
        if let Some(store) = &self.fragments
            && let Ok(handle) = store.append(prefix, fragment)
        {
            return handle;
        }
        let mut combined = prefix.load().unwrap_or_default();
        combined.push_str(fragment);
        Text::inline(combined)
    }

    fn load_snapshot(&mut self, snap: &LivePreviewSnapshot) {
        self.reset(snap.invocation.as_ref().map(from_invocation_dto));
        self.frame.incomplete = snap.incomplete;
        for seg in &snap.segments {
            let text = self.text_handle(&seg.text);
            let (tool, output) = match &seg.tool {
                Some(t) if t.output => (
                    None,
                    Some(mf_chat::ToolOutputContext {
                        model_call_id: seg.model_call_id.clone(),
                        tool_call_id: t.id.clone().unwrap_or_default(),
                        name: t.name.clone().unwrap_or_default(),
                    }),
                ),
                Some(t) => (
                    Some(ToolCallPreview {
                        index: t.index,
                        id: t.id.clone(),
                        name: t.name.clone(),
                    }),
                    None,
                ),
                None => (None, None),
            };
            self.frame.segments.push(Arc::new(PreviewSegment {
                model_call_id: seg.model_call_id.clone(),
                text,
                tool,
                output,
            }));
        }
        for sub in &snap.subagents {
            self.frame.subagent_order.push(sub.call_path_key.clone());
            self.frame
                .subagents
                .insert(sub.call_path_key.clone(), from_live_subagent_dto(sub));
        }
        self.frame.revision = self.frame.revision.saturating_add(1);
    }

    fn apply_delta(&mut self, invocation: &Invocation, delta: &PreviewDelta) {
        if self.frame.invocation.as_ref() != Some(invocation) {
            self.reset(Some(invocation.clone()));
        }
        self.frame.revision = self.frame.revision.saturating_add(1);
        match delta {
            PreviewDelta::Text { delta } => {
                if let Some(pos) = self.frame.segments.iter().rposition(|s| {
                    s.model_call_id == delta.model_call_id && s.tool.is_none() && s.output.is_none()
                }) {
                    let prev_text = self.frame.segments[pos].text.clone();
                    let next_text = self.append_text(&prev_text, &delta.text);
                    self.frame.segments[pos] = Arc::new(PreviewSegment {
                        model_call_id: delta.model_call_id.clone(),
                        text: next_text,
                        tool: None,
                        output: None,
                    });
                } else {
                    let text = self.text_handle(&delta.text);
                    self.frame.segments.push(Arc::new(PreviewSegment {
                        model_call_id: delta.model_call_id.clone(),
                        text,
                        tool: None,
                        output: None,
                    }));
                }
            }
            PreviewDelta::ToolCall { delta } => {
                if let Some(pos) = self.frame.segments.iter().rposition(|s| {
                    s.model_call_id == delta.model_call_id
                        && s.tool.as_ref().is_some_and(|t| t.index == delta.index)
                }) {
                    let prev_text = self.frame.segments[pos].text.clone();
                    let old_tool = self.frame.segments[pos].tool.clone().unwrap();
                    let next_text = self.append_text(&prev_text, &delta.arguments);
                    self.frame.segments[pos] = Arc::new(PreviewSegment {
                        model_call_id: delta.model_call_id.clone(),
                        text: next_text,
                        tool: Some(ToolCallPreview {
                            index: delta.index,
                            id: delta.id.clone().or(old_tool.id),
                            name: delta.name.clone().or(old_tool.name),
                        }),
                        output: None,
                    });
                } else {
                    let text = self.text_handle(&delta.arguments);
                    self.frame.segments.push(Arc::new(PreviewSegment {
                        model_call_id: delta.model_call_id.clone(),
                        text,
                        tool: Some(ToolCallPreview {
                            index: delta.index,
                            id: delta.id.clone(),
                            name: delta.name.clone(),
                        }),
                        output: None,
                    }));
                }
            }
            PreviewDelta::ToolOutput { delta } => {
                let text = self.text_handle(&delta.value);
                if let Some(existing) = self.frame.segments.iter_mut().rev().find(|s| {
                    s.model_call_id == delta.context.model_call_id
                        && s.output
                            .as_ref()
                            .is_some_and(|o| o.tool_call_id == delta.context.tool_call_id)
                }) {
                    *existing = Arc::new(PreviewSegment {
                        model_call_id: delta.context.model_call_id.clone(),
                        text,
                        tool: None,
                        output: Some(delta.context.clone()),
                    });
                } else {
                    self.frame.segments.push(Arc::new(PreviewSegment {
                        model_call_id: delta.context.model_call_id.clone(),
                        text,
                        tool: None,
                        output: Some(delta.context.clone()),
                    }));
                }
            }
            PreviewDelta::SubAgent { delta } => {
                let _ = self.frame.apply_subagent(delta);
            }
        }
    }
}

pub struct RemoteChatController {
    shared: Arc<RemoteShared>,
    events_rx: Receiver<ChatEvent>,
    initial_session: Option<String>,
    initial_model: Option<String>,
    initial_context_window: Option<u64>,
    loading_default_model: bool,
    pump: Option<JoinHandle<()>>,
}

impl RemoteChatController {
    pub fn connect(
        config: RemoteConfig,
        server: &ServerInfo,
        mode: AttachMode,
        initial_session: Option<String>,
    ) -> Result<Self, ChatRunError> {
        Self::connect_with_flow(config, server, mode, initial_session, None)
    }

    pub fn connect_with_flow(
        config: RemoteConfig,
        server: &ServerInfo,
        mode: AttachMode,
        initial_session: Option<String>,
        flow_name: Option<String>,
    ) -> Result<Self, ChatRunError> {
        let description: WorkflowDescription = serde_json::from_value(server.description.clone())
            .map_err(|error| ChatRunError::Remote {
            message: format!("invalid workflow description from server: {error}"),
        })?;
        let chat = server.chat.as_ref().ok_or_else(|| ChatRunError::Remote {
            message: "server is not running in chat mode".into(),
        })?;
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .map_err(|error| ChatRunError::Io {
                    operation: "start remote chat client runtime",
                    source: error,
                })?,
        );
        let base_http =
            HttpClient::new(config.endpoint.clone(), config.token.clone()).map_err(|e| {
                ChatRunError::Remote {
                    message: e.to_string(),
                }
            })?;
        let http = match &flow_name {
            Some(name) => base_http.with_flow(name.clone()),
            None => base_http,
        };
        let ws = WsClientHandle::spawn(
            runtime.handle(),
            config.endpoint.clone(),
            config.token.clone(),
        );
        let client_id = ws.client_id().to_owned();
        let (events_tx, events_rx) = mpsc::channel();
        let shared = Arc::new(RemoteShared {
            runtime,
            http,
            ws,
            mode,
            endpoint_label: config.endpoint.display_label(),
            flow_name,
            observe: config.observe,
            client_id,
            active_session: Mutex::new(None),
            active_invocation: Mutex::new(None),
            busy: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            supports_steering: AtomicBool::new(chat.supports_steering),
            supports_model_selection: AtomicBool::new(chat.supports_model_selection),
            connection: Mutex::new(ConnectionState::Connecting),
            followups: Mutex::new(Vec::new()),
            steering: Mutex::new(Vec::new()),
            pending_confirmations: Mutex::new(Vec::new()),
            description: Mutex::new(description),
            preview: Mutex::new(ClientPreview::default()),
            observation: Mutex::new(None),
            fragments: Mutex::new(Fragments::open().ok()),
            events_tx,
        });

        let pump_shared = Arc::clone(&shared);
        let pump = thread::Builder::new()
            .name("mf-chat-remote-pump".into())
            .spawn(move || pump_ws_events(pump_shared))
            .map_err(|source| ChatRunError::Io {
                operation: "start remote chat event pump",
                source,
            })?;

        let controller = Self {
            shared,
            events_rx,
            initial_session: initial_session.clone(),
            initial_model: chat.active_model.clone(),
            initial_context_window: chat.active_context_window,
            loading_default_model: chat.loading_default_model,
            pump: Some(pump),
        };

        if let Some(session_id) = initial_session {
            let _ = controller.send(ChatCommand::Load {
                session_id,
                before: None,
            });
        }

        Ok(controller)
    }

    pub fn attach_mode(&self) -> AttachMode {
        self.shared.mode
    }

    pub fn endpoint_label(&self) -> &str {
        &self.shared.endpoint_label
    }

    pub fn flow_name(&self) -> Option<&str> {
        self.shared.flow_name.as_deref()
    }

    pub fn initial_session_id(&self) -> Option<&str> {
        self.initial_session.as_deref()
    }

    pub fn connection_state(&self) -> ConnectionState {
        self.shared.connection.lock().unwrap().clone()
    }

    pub fn supports_steering(&self) -> bool {
        self.shared.supports_steering.load(Ordering::Acquire)
    }

    pub fn supports_model_selection(&self) -> bool {
        self.shared.supports_model_selection.load(Ordering::Acquire)
    }

    pub fn initial_model(&self) -> Option<&str> {
        self.initial_model.as_deref()
    }

    pub fn initial_context_window(&self) -> Option<u64> {
        self.initial_context_window
    }

    pub fn loading_default_model(&self) -> bool {
        self.loading_default_model
    }

    pub fn busy(&self) -> bool {
        self.shared.busy.load(Ordering::Acquire)
    }

    pub fn try_event(&self) -> Option<ChatEvent> {
        self.events_rx.try_recv().ok()
    }

    pub fn pending_next_entries(&self, session_id: &str) -> Vec<(u64, Arc<str>)> {
        if self.shared.active_session.lock().unwrap().as_deref() != Some(session_id) {
            return Vec::new();
        }
        self.shared
            .followups
            .lock()
            .unwrap()
            .iter()
            .map(|e| (e.id, Arc::from(e.text.as_str())))
            .collect()
    }

    pub fn pending_steering_entries(&self, invocation: &Invocation) -> Vec<(u64, Arc<str>)> {
        if self.shared.active_invocation.lock().unwrap().as_ref() != Some(invocation) {
            return Vec::new();
        }
        self.shared
            .steering
            .lock()
            .unwrap()
            .iter()
            .map(|e| (e.id, Arc::from(e.text.as_str())))
            .collect()
    }

    pub fn send(&self, command: ChatCommand) -> Result<(), ChatRunError> {
        let shared = Arc::clone(&self.shared);
        if matches!(
            command,
            ChatCommand::Submit { .. } | ChatCommand::Retry { .. }
        ) {
            shared.busy.store(true, Ordering::Release);
        }
        let runtime = Arc::clone(&shared.runtime);
        runtime.spawn(async move {
            handle_command(shared, command).await;
        });
        Ok(())
    }

    pub fn queue_next(&self, session_id: &str, text: String) -> Result<(), ChatRunError> {
        let shared = Arc::clone(&self.shared);
        let session_id = session_id.to_owned();
        let reply = shared.runtime.block_on(shared.http.queue_input(
            &session_id,
            &QueueInputRequest {
                text,
                expected_revision: None,
                client_id: Some(shared.client_id.clone()),
            },
        ));
        match reply {
            Ok(reply) => {
                *shared.followups.lock().unwrap() = reply.snapshot.followups;
                *shared.steering.lock().unwrap() = reply.snapshot.steering;
                Ok(())
            }
            Err(error) => Err(ChatRunError::Remote {
                message: error.to_string(),
            }),
        }
    }

    pub fn withdraw_last_next(&self, session_id: &str) -> Option<String> {
        let shared = Arc::clone(&self.shared);
        let reply = shared
            .runtime
            .block_on(shared.http.withdraw_queue(
                session_id,
                &WithdrawRequest {
                    id: None,
                    client_id: Some(shared.client_id.clone()),
                },
            ))
            .ok()?;
        *shared.followups.lock().unwrap() = reply.snapshot.followups;
        *shared.steering.lock().unwrap() = reply.snapshot.steering;
        reply.text
    }

    pub fn steer(&self, target: &Invocation, text: String) -> Result<(), ChatRunError> {
        let shared = Arc::clone(&self.shared);
        let reply = shared.runtime.block_on(shared.http.steer_input(
            &target.session_id,
            &SteerInputRequest {
                text,
                expected_revision: None,
                client_id: Some(shared.client_id.clone()),
            },
        ));
        match reply {
            Ok(reply) => {
                *shared.followups.lock().unwrap() = reply.snapshot.followups;
                *shared.steering.lock().unwrap() = reply.snapshot.steering;
                Ok(())
            }
            Err(error) => Err(ChatRunError::Remote {
                message: error.to_string(),
            }),
        }
    }

    pub fn withdraw_last_steering(&self, target: &Invocation) -> Option<String> {
        let shared = Arc::clone(&self.shared);
        let reply = shared
            .runtime
            .block_on(shared.http.withdraw_steer(
                &target.session_id,
                &WithdrawRequest {
                    id: None,
                    client_id: Some(shared.client_id.clone()),
                },
            ))
            .ok()?;
        *shared.followups.lock().unwrap() = reply.snapshot.followups;
        *shared.steering.lock().unwrap() = reply.snapshot.steering;
        reply.text
    }

    pub fn respond_tool_confirmation(
        &self,
        session_id: &str,
        confirmation_id: &str,
        approved: bool,
        reason: String,
    ) -> Result<(), ChatRunError> {
        let shared = Arc::clone(&self.shared);
        let reply = shared
            .runtime
            .block_on(shared.http.respond_tool_confirmation(
                session_id,
                confirmation_id,
                &RespondToolConfirmationRequest {
                    approved,
                    reason,
                    expected_revision: None,
                    client_id: Some(shared.client_id.clone()),
                },
            ));
        match reply {
            Ok(reply) => {
                let confirmations = reply.snapshot.pending_confirmations;
                *shared.pending_confirmations.lock().unwrap() = confirmations.clone();
                let _ = shared
                    .events_tx
                    .send(ChatEvent::ToolConfirmations(confirmations));
                Ok(())
            }
            Err(error) => Err(ChatRunError::Remote {
                message: error.to_string(),
            }),
        }
    }

    pub fn reload(&self) -> Result<ReloadDisposition, ChatRunError> {
        let shared = Arc::clone(&self.shared);
        let active = shared.active_session.lock().unwrap().clone();
        let path_ok = shared
            .runtime
            .block_on(shared.http.reload_with_session(active.as_deref()));
        match path_ok {
            Ok(reply) => Ok(match reply.disposition {
                WireReloadDisposition::Completed => ReloadDisposition::Started,
                WireReloadDisposition::Queued { .. } => ReloadDisposition::Queued(None),
            }),
            Err(error) => Err(ChatRunError::Remote {
                message: error.to_string(),
            }),
        }
    }

    pub fn cancel(&self) {
        let shared = Arc::clone(&self.shared);
        let session_id = shared.active_session.lock().unwrap().clone();
        if let Some(session_id) = session_id {
            let runtime = Arc::clone(&shared.runtime);
            runtime.spawn(async move {
                let _ = shared.http.cancel_session(&session_id).await;
            });
        }
    }

    /// Fetch a history range on demand from the server (for `history::History`).
    pub fn fetch_display_range(
        &self,
        session_id: &str,
        range: Range<i64>,
    ) -> Result<display::Page, ChatError> {
        let shared = Arc::clone(&self.shared);
        fetch_display_page_sync(&shared, session_id, range)
    }

    /// Fetch a persisted sub-agent transcript page on demand (for `history::SubAgentCache`).
    pub fn fetch_agent_run_page(
        &self,
        run_id: &str,
        range: Range<i64>,
    ) -> Result<AgentRunPage, ChatError> {
        let shared = Arc::clone(&self.shared);
        fetch_agent_run_page_sync(&shared, run_id, range)
    }

    /// Create a background-thread-safe fetcher for `history::History::request_with`.
    pub fn history_fetcher(
        &self,
        session_id: &str,
        range: Range<i64>,
    ) -> impl FnOnce() -> Result<display::Page, ChatError> + Send + 'static {
        let shared = Arc::clone(&self.shared);
        let session_id = session_id.to_owned();
        move || fetch_display_page_sync(&shared, &session_id, range)
    }

    /// Create a background-thread-safe fetcher for `history::SubAgentCache::request_with`.
    pub fn subagent_fetcher(
        &self,
        run_id: &str,
    ) -> impl FnOnce() -> Result<AgentRunPage, ChatError> + Send + 'static {
        let shared = Arc::clone(&self.shared);
        let run_id = run_id.to_owned();
        move || fetch_agent_run_page_sync(&shared, &run_id, 0..1000)
    }

    pub fn close(mut self) -> Result<(), ChatRunError> {
        self.stop_inner();
        Ok(())
    }

    fn stop_inner(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        if let Some(handle) = self.pump.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RemoteChatController {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn switch_ws_subscription(shared: &RemoteShared, session_id: &str) {
    let previous = {
        let mut active = shared.active_session.lock().unwrap();
        if active.as_deref() == Some(session_id) {
            return;
        }
        active.replace(session_id.to_owned())
    };
    if let Some(old) = previous {
        shared.ws.unsubscribe_session(&old);
        if shared.observe {
            shared.ws.subscribe_observation(
                ObservationTarget::Session { session_id: old },
                false,
                None,
            );
        }
    }
    shared.ws.subscribe_session(session_id.to_owned(), None);
    if shared.observe {
        shared.ws.subscribe_observation(
            ObservationTarget::Session {
                session_id: session_id.to_owned(),
            },
            true,
            None,
        );
    }
}

fn clear_ws_subscription(shared: &RemoteShared, session_id: &str) {
    let cleared = {
        let mut active = shared.active_session.lock().unwrap();
        if active.as_deref() == Some(session_id) {
            active.take()
        } else {
            None
        }
    };
    if let Some(old) = cleared {
        shared.ws.unsubscribe_session(&old);
        if shared.observe {
            shared.ws.subscribe_observation(
                ObservationTarget::Session { session_id: old },
                false,
                None,
            );
        }
        shared.busy.store(false, Ordering::Release);
        *shared.active_invocation.lock().unwrap() = None;
        shared.followups.lock().unwrap().clear();
        shared.steering.lock().unwrap().clear();
        shared.preview.lock().unwrap().reset(None);
        *shared.observation.lock().unwrap() = None;
    }
}

async fn handle_command(shared: Arc<RemoteShared>, command: ChatCommand) {
    match command {
        ChatCommand::ListSessions { after } => {
            match shared.http.list_sessions(false, 50, after.as_deref()).await {
                Ok(reply) => {
                    let page = SessionPage {
                        sessions: reply.sessions.into_iter().map(from_session_dto).collect(),
                        next_after: reply.next_after,
                    };
                    let _ = shared.events_tx.send(ChatEvent::Sessions(page));
                }
                Err(error) => {
                    let _ = shared.events_tx.send(ChatEvent::Error {
                        admission: false,
                        source: ChatRunError::Remote {
                            message: error.to_string(),
                        },
                    });
                }
            }
        }
        ChatCommand::DeleteSession { session_id } => {
            match shared.http.delete_session(&session_id).await {
                Ok(reply) => {
                    clear_ws_subscription(&shared, &session_id);
                    let notice = match reply.title {
                        Some(title) => format!("Deleted chat \"{title}\""),
                        None => "Deleted chat".into(),
                    };
                    let _ = shared.events_tx.send(ChatEvent::SessionDeleted {
                        id: session_id,
                        notice: Some(notice),
                    });
                }
                Err(error) => {
                    let _ = shared.events_tx.send(ChatEvent::Error {
                        admission: false,
                        source: ChatRunError::Remote {
                            message: error.to_string(),
                        },
                    });
                }
            }
        }
        ChatCommand::Load { session_id, before } => {
            switch_ws_subscription(&shared, &session_id);
            match shared.http.session_state(&session_id).await {
                Ok(snap) => {
                    let end = before.unwrap_or(snap.session.next_sequence);
                    let end = end.clamp(0, snap.session.next_sequence);
                    let start = (end - 50).max(0);
                    let shared_fetch = Arc::clone(&shared);
                    let sid = session_id.clone();
                    let page_res = tokio::task::spawn_blocking(move || {
                        fetch_display_page_sync(&shared_fetch, &sid, start..end)
                    })
                    .await;
                    match page_res {
                        Ok(Ok(page)) => {
                            let session = from_session_dto(snap.session.clone());
                            let _ = shared.events_tx.send(ChatEvent::Loaded {
                                session,
                                page,
                                context_tokens: snap.context_tokens,
                            });
                            apply_session_snapshot(&shared, *Box::new(snap));
                        }
                        Ok(Err(error)) => {
                            let _ = shared.events_tx.send(ChatEvent::Error {
                                admission: false,
                                source: ChatRunError::Domain { source: error },
                            });
                        }
                        Err(_) => {}
                    }
                }
                Err(error) => {
                    let _ = shared.events_tx.send(ChatEvent::Error {
                        admission: false,
                        source: ChatRunError::Remote {
                            message: error.to_string(),
                        },
                    });
                }
            }
        }
        ChatCommand::ListModels => match shared.http.list_models().await {
            Ok(reply) => {
                let models = reply
                    .models
                    .into_iter()
                    .map(|m| ModelInfo {
                        id: m.id,
                        name: None,
                        owned_by: m.owned_by,
                        created_at: None,
                        context_window: m.context_window,
                        max_output_tokens: None,
                    })
                    .collect();
                let _ = shared.events_tx.send(ChatEvent::Models(Ok(models)));
            }
            Err(error) => {
                let _ = shared
                    .events_tx
                    .send(ChatEvent::Models(Err(error.to_string())));
            }
        },
        ChatCommand::ListSchedules => match shared.http.list_schedules(None).await {
            Ok(reply) => {
                let _ = shared
                    .events_tx
                    .send(ChatEvent::Schedules(Ok(reply.schedules)));
            }
            Err(error) => {
                let _ = shared
                    .events_tx
                    .send(ChatEvent::Schedules(Err(error.to_string())));
            }
        },
        ChatCommand::ToggleSchedule { id, enabled } => match shared
            .http
            .update_schedule(
                &id,
                &UpdateScheduleRequest {
                    enabled: Some(enabled),
                    ..Default::default()
                },
            )
            .await
        {
            Ok(schedule) => {
                let label = crate::remote::schedules_ui::schedule_display_name(&schedule);
                let verb = if enabled { "Resumed" } else { "Paused" };
                let _ = shared.events_tx.send(ChatEvent::ScheduleUpserted {
                    schedule: Box::new(schedule),
                    notice: Some(format!("{verb} schedule `{label}`")),
                });
            }
            Err(error) => {
                let _ = shared.events_tx.send(ChatEvent::ScheduleNotice(format!(
                    "Schedule update failed: {error}"
                )));
            }
        },
        ChatCommand::DeleteSchedule { id } => match shared.http.delete_schedule(&id).await {
            Ok(_) => {
                let short = crate::remote::schedules_ui::short_schedule_id(&id);
                let _ = shared.events_tx.send(ChatEvent::ScheduleDeleted {
                    id: id.clone(),
                    notice: Some(format!("Deleted schedule `{short}`")),
                });
            }
            Err(error) => {
                let _ = shared
                    .events_tx
                    .send(ChatEvent::ScheduleNotice(format!("Delete failed: {error}")));
            }
        },
        ChatCommand::SelectModel { model } => match shared
            .http
            .select_model(&SelectModelRequest { model })
            .await
        {
            Ok(reply) => {
                let _ = shared.events_tx.send(ChatEvent::ModelSelected {
                    model: reply.model,
                    context_window: reply.context_window,
                    automatic: false,
                    warning: reply.warning,
                });
            }
            Err(error) => {
                let _ = shared.events_tx.send(ChatEvent::Error {
                    admission: false,
                    source: ChatRunError::Remote {
                        message: error.to_string(),
                    },
                });
            }
        },
        ChatCommand::Submit { session_id, prompt } => {
            let sid = match session_id {
                Some(id) => id,
                None => match shared
                    .http
                    .create_session(&CreateSessionRequest {
                        title: None,
                        prompt_title: Some(prompt.clone()),
                        max_title_chars: Some(48),
                        system: None,
                    })
                    .await
                {
                    Ok(created) => created.id,
                    Err(error) => {
                        shared.busy.store(false, Ordering::Release);
                        let _ = shared.events_tx.send(ChatEvent::Error {
                            admission: true,
                            source: ChatRunError::Remote {
                                message: error.to_string(),
                            },
                        });
                        return;
                    }
                },
            };
            switch_ws_subscription(&shared, &sid);
            *shared.observation.lock().unwrap() = None;
            match shared
                .http
                .submit_turn(
                    &sid,
                    &SubmitTurnRequest {
                        prompt: prompt.clone(),
                        expected_revision: None,
                        queue_if_busy: false,
                        client_id: Some(shared.client_id.clone()),
                    },
                )
                .await
            {
                Ok(SubmitTurnReply::Started {
                    invocation,
                    snapshot,
                }) => {
                    let inv = from_invocation_dto(&invocation);
                    *shared.followups.lock().unwrap() = snapshot.followups;
                    *shared.steering.lock().unwrap() = snapshot.steering;
                    emit_submitted_once(&shared, from_session_dto(snapshot.session), inv, prompt);
                }
                Ok(SubmitTurnReply::Queued { snapshot, .. }) => {
                    *shared.followups.lock().unwrap() = snapshot.followups;
                    *shared.steering.lock().unwrap() = snapshot.steering;
                }
                Err(error) => {
                    shared.busy.store(false, Ordering::Release);
                    let _ = shared.events_tx.send(ChatEvent::Error {
                        admission: true,
                        source: ChatRunError::Remote {
                            message: error.to_string(),
                        },
                    });
                }
            }
        }
        ChatCommand::Retry { turn_id } => {
            let Some(sid) = shared.active_session.lock().unwrap().clone() else {
                shared.busy.store(false, Ordering::Release);
                return;
            };
            *shared.observation.lock().unwrap() = None;
            match shared
                .http
                .retry_turn(
                    &sid,
                    &RetryTurnRequest {
                        turn_id: Some(turn_id),
                        expected_revision: None,
                        client_id: Some(shared.client_id.clone()),
                    },
                )
                .await
            {
                Ok(SubmitTurnReply::Started {
                    invocation,
                    snapshot,
                }) => {
                    let inv = from_invocation_dto(&invocation);
                    let prompt = snapshot.active_prompt.unwrap_or_default();
                    emit_submitted_once(&shared, from_session_dto(snapshot.session), inv, prompt);
                }
                Ok(SubmitTurnReply::Queued { .. }) => {}
                Err(error) => {
                    shared.busy.store(false, Ordering::Release);
                    let _ = shared.events_tx.send(ChatEvent::Error {
                        admission: true,
                        source: ChatRunError::Remote {
                            message: error.to_string(),
                        },
                    });
                }
            }
        }
        ChatCommand::Save | ChatCommand::Abandon => {
            let Some(sid) = shared.active_session.lock().unwrap().clone() else {
                return;
            };
            let action = if matches!(command, ChatCommand::Save) {
                RecoveryAction::Save
            } else {
                RecoveryAction::Discard
            };
            if let Err(error) = shared
                .http
                .recover_session(
                    &sid,
                    &RecoveryRequest {
                        action,
                        expected_revision: None,
                    },
                )
                .await
            {
                let _ = shared.events_tx.send(ChatEvent::Error {
                    admission: false,
                    source: ChatRunError::Remote {
                        message: error.to_string(),
                    },
                });
            }
        }
        ChatCommand::Reload => {
            let active = shared.active_session.lock().unwrap().clone();
            if let Err(error) = shared.http.reload_with_session(active.as_deref()).await {
                let _ = shared.events_tx.send(ChatEvent::Error {
                    admission: false,
                    source: ChatRunError::Remote {
                        message: error.to_string(),
                    },
                });
            }
        }
    }
}

fn pump_ws_events(shared: Arc<RemoteShared>) {
    while !shared.closed.load(Ordering::Acquire) {
        let mut drained = false;
        while let Some(event) = shared.ws.try_recv() {
            drained = true;
            match event {
                RemoteEvent::Connection(state) => {
                    *shared.connection.lock().unwrap() = state.clone();
                    let _ = shared.events_tx.send(ChatEvent::Connection(state));
                }
                RemoteEvent::ObservationFrame(frame) => {
                    if let Some((run_id, obs)) = shared.observation.lock().unwrap().as_ref()
                        && run_id == &frame.run_id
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
                RemoteEvent::Message(msg) => handle_ws_message(&shared, *msg),
            }
        }
        if !drained {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn handle_ws_message(shared: &Arc<RemoteShared>, msg: WsServerMessage) {
    match msg {
        WsServerMessage::GlobalEvent { event } => match event {
            GlobalEvent::ModelSelected {
                flow,
                model,
                context_window,
                automatic,
                warning,
            } => {
                if shared.flow_name.is_some() && flow != shared.flow_name {
                    return;
                }
                let _ = shared.events_tx.send(ChatEvent::ModelSelected {
                    model,
                    context_window,
                    automatic,
                    warning,
                });
            }
            GlobalEvent::ContextWindowUpdated {
                flow,
                model,
                context_window,
            } => {
                if shared.flow_name.is_some() && flow != shared.flow_name {
                    return;
                }
                let _ = shared.events_tx.send(ChatEvent::ContextWindow {
                    model,
                    context_window,
                });
            }
            GlobalEvent::WorkflowReloaded {
                flow,
                server,
                warning,
            } => {
                if shared.flow_name.is_some() && flow != shared.flow_name {
                    return;
                }
                if let Ok(description) =
                    serde_json::from_value::<WorkflowDescription>(server.description.clone())
                {
                    *shared.description.lock().unwrap() = description.clone();
                    if let Some(chat) = server.chat {
                        shared
                            .supports_steering
                            .store(chat.supports_steering, Ordering::Release);
                        shared
                            .supports_model_selection
                            .store(chat.supports_model_selection, Ordering::Release);
                        let _ = shared.events_tx.send(ChatEvent::Reloaded {
                            description: Box::new(description),
                            supports_steering: chat.supports_steering,
                            supports_model_selection: chat.supports_model_selection,
                            model: chat.active_model,
                            context_window: chat.active_context_window,
                            loading_default_model: chat.loading_default_model,
                            workflow_name: shared.flow_name.clone().unwrap_or(server.workflow_name),
                            warning,
                        });
                    }
                }
            }
            GlobalEvent::FlowReloaded { flow, warning } => {
                if shared.flow_name.as_deref() != Some(flow.name.as_str()) {
                    return;
                }
                if let Ok(description) =
                    serde_json::from_value::<WorkflowDescription>(flow.description.clone())
                {
                    *shared.description.lock().unwrap() = description.clone();
                    if let Some(chat) = flow.chat {
                        shared
                            .supports_steering
                            .store(chat.supports_steering, Ordering::Release);
                        shared
                            .supports_model_selection
                            .store(chat.supports_model_selection, Ordering::Release);
                        let _ = shared.events_tx.send(ChatEvent::Reloaded {
                            description: Box::new(description),
                            supports_steering: chat.supports_steering,
                            supports_model_selection: chat.supports_model_selection,
                            model: chat.active_model,
                            context_window: chat.active_context_window,
                            loading_default_model: chat.loading_default_model,
                            workflow_name: flow.name,
                            warning,
                        });
                    }
                }
            }
            GlobalEvent::FlowUnregistered { name } => {
                if shared.flow_name.as_deref() == Some(name.as_str()) {
                    let _ = shared.events_tx.send(ChatEvent::Error {
                        admission: false,
                        source: ChatRunError::Remote {
                            message: format!(
                                "flow `{name}` was unregistered on server (press Ctrl+F or /flows to switch)"
                            ),
                        },
                    });
                }
            }
            GlobalEvent::FlowRegistered { .. } => {}
            GlobalEvent::ScheduleCreated { schedule }
            | GlobalEvent::ScheduleUpdated { schedule } => {
                if shared.flow_name.is_none()
                    || shared.flow_name.as_deref() == Some(schedule.flow.as_str())
                {
                    let _ = shared.events_tx.send(ChatEvent::ScheduleUpserted {
                        schedule,
                        notice: None,
                    });
                }
            }
            GlobalEvent::ScheduleDeleted { id, flow } => {
                if shared.flow_name.is_none() || shared.flow_name.as_deref() == Some(flow.as_str())
                {
                    let _ = shared
                        .events_tx
                        .send(ChatEvent::ScheduleDeleted { id, notice: None });
                }
            }
            GlobalEvent::SessionDeleted { id, flow } => {
                if shared.flow_name.is_some() && flow != shared.flow_name {
                    return;
                }
                clear_ws_subscription(shared, &id);
                let _ = shared
                    .events_tx
                    .send(ChatEvent::SessionDeleted { id, notice: None });
            }
        },
        WsServerMessage::SessionSnapshot { snapshot } => {
            apply_session_snapshot(shared, *snapshot);
        }
        WsServerMessage::SessionEvent { envelope } => {
            let envelope = *envelope;
            if shared.active_session.lock().unwrap().as_deref()
                != Some(envelope.session_id.as_str())
            {
                return;
            }
            match envelope.event {
                SessionEvent::Submitted {
                    session,
                    invocation,
                    prompt,
                    ..
                } => {
                    let inv = from_invocation_dto(&invocation);
                    emit_submitted_once(shared, from_session_dto(session), inv, prompt);
                }
                SessionEvent::NextTurnClaimed { invocation, .. } => {
                    let inv = from_invocation_dto(&invocation);
                    let _ = shared
                        .events_tx
                        .send(ChatEvent::RemoteTurnClaimed { invocation: inv });
                }
                SessionEvent::PreviewDelta { invocation, delta } => {
                    if let Ok(delta) = serde_json::from_value::<PreviewDelta>(delta) {
                        let inv = from_invocation_dto(&invocation);
                        let frame = {
                            let mut preview = shared.preview.lock().unwrap();
                            preview.apply_delta(&inv, &delta);
                            preview.frame.clone()
                        };
                        let _ = shared.events_tx.send(ChatEvent::Preview {
                            invocation: inv,
                            preview: frame,
                        });
                    }
                }
                SessionEvent::CompactingChanged { invocation, active } => {
                    let _ = shared.events_tx.send(ChatEvent::Compacting {
                        invocation: from_invocation_dto(&invocation),
                        active,
                    });
                }
                SessionEvent::QueueUpdated {
                    followups,
                    steering,
                } => {
                    *shared.followups.lock().unwrap() = followups;
                    *shared.steering.lock().unwrap() = steering;
                }
                SessionEvent::TurnFinished {
                    invocation,
                    phase,
                    detail,
                    notice,
                    diagnostics,
                    result,
                    saved,
                    stderr,
                    capture_error,
                    retained,
                    ..
                } => {
                    let inv = from_invocation_dto(&invocation);
                    let has_retained = retained.is_some();
                    shared.busy.store(has_retained, Ordering::Release);
                    if !has_retained {
                        *shared.active_invocation.lock().unwrap() = None;
                    }
                    let parsed_result = result
                        .and_then(|v| serde_json::from_value::<mf_chat::ConversationResult>(v).ok())
                        .or_else(|| {
                            retained.as_ref().and_then(|r| {
                                r.result.clone().and_then(|v| {
                                    serde_json::from_value::<mf_chat::ConversationResult>(v).ok()
                                })
                            })
                        });
                    let _ = shared.events_tx.send(ChatEvent::RemoteFinished {
                        invocation: inv,
                        phase,
                        detail,
                        notice,
                        diagnostics,
                        result: parsed_result,
                        saved,
                        retained: has_retained,
                        stderr,
                        capture_error,
                    });
                }
                SessionEvent::UnsentReturned { returned } => {
                    emit_returned_input(shared, envelope.session_id, returned);
                }
                SessionEvent::SessionUpdated { session } => {
                    let sid = session.id.clone();
                    let end = session.next_sequence;
                    let start = (end - 50).max(0);
                    if let Ok((page, context_tokens)) =
                        fetch_display_page_with_tokens_sync(shared, &sid, start..end)
                    {
                        let _ = shared.events_tx.send(ChatEvent::Loaded {
                            session: from_session_dto(session),
                            page,
                            context_tokens,
                        });
                    }
                }
                SessionEvent::ToolExecutionUpdated { .. } => {}
                SessionEvent::ToolConfirmationsUpdated { confirmations } => {
                    *shared.pending_confirmations.lock().unwrap() = confirmations.clone();
                    let _ = shared
                        .events_tx
                        .send(ChatEvent::ToolConfirmations(confirmations));
                }
            }
        }
        WsServerMessage::ObservationStarted {
            target: ObservationTarget::Session { session_id },
            run,
            description,
        } => {
            if shared.active_session.lock().unwrap().as_deref() != Some(session_id.as_str()) {
                return;
            }
            let desc = description
                .and_then(|v| serde_json::from_value::<WorkflowDescription>(v).ok())
                .unwrap_or_else(|| shared.description.lock().unwrap().clone());
            let parsed_run_id =
                RunId::try_from(run.run_id.clone()).unwrap_or_else(|_| RunId::new());
            if let Ok(reader) = ObservationReader::detached(desc, parsed_run_id) {
                let obs = LocalObservation::remote(reader, Duration::from_millis(run.elapsed_ms));
                *shared.observation.lock().unwrap() = Some((run.run_id, obs.clone()));
                let _ = shared.events_tx.send(ChatEvent::Observing(obs));
            }
        }
        WsServerMessage::ObservationOutput {
            run_id,
            stream: ObservationStream::Stderr,
            text,
            ..
        } => {
            if let Some((active_id, obs)) = shared.observation.lock().unwrap().as_ref()
                && active_id == &run_id
            {
                obs.push_stderr(&text);
            }
        }
        WsServerMessage::ObservationFinished {
            run_id,
            exit_code,
            signal,
            elapsed_ms,
            capture_error,
            ..
        } => {
            if let Some((active_id, obs)) = shared.observation.lock().unwrap().as_ref()
                && active_id == &run_id
            {
                if let Some(err) = capture_error {
                    obs.set_capture_error(err);
                }
                obs.mark_finished(exit_code, signal, Duration::from_millis(elapsed_ms));
            }
        }
        WsServerMessage::Error(error) => {
            let _ = shared.events_tx.send(ChatEvent::Error {
                admission: false,
                source: ChatRunError::Remote {
                    message: error.message,
                },
            });
        }
        _ => {}
    }
}

fn emit_submitted_once(
    shared: &RemoteShared,
    session: Session,
    invocation: Invocation,
    prompt: String,
) {
    {
        let mut active = shared.active_invocation.lock().unwrap();
        if active.as_ref() == Some(&invocation) {
            return;
        }
        *active = Some(invocation.clone());
    }
    shared.busy.store(true, Ordering::Release);
    shared
        .preview
        .lock()
        .unwrap()
        .reset(Some(invocation.clone()));
    let _ = shared.events_tx.send(ChatEvent::Submitted {
        session,
        invocation,
        prompt,
    });
    // If ObservationStarted raced ahead of Submitted over the separate WS task, re-attach it.
    if let Some((_, obs)) = shared.observation.lock().unwrap().as_ref() {
        let _ = shared.events_tx.send(ChatEvent::Observing(obs.clone()));
    }
}

fn emit_returned_input(shared: &RemoteShared, session_id: String, returned: ReturnedInput) {
    if !returned
        .target_client_id
        .as_deref()
        .is_none_or(|id| id == shared.client_id)
    {
        return;
    }
    shared.ws.ack_returned(session_id.clone(), returned.id);
    match returned.kind {
        ReturnedInputKind::Steering => {
            if let Some(inv) = returned
                .invocation
                .as_ref()
                .map(from_invocation_dto)
                .or_else(|| shared.active_invocation.lock().unwrap().clone())
            {
                let _ = shared.events_tx.send(ChatEvent::UnsentSteering {
                    invocation: inv,
                    prompts: vec![returned.text],
                });
            }
        }
        ReturnedInputKind::NextTurn => {
            let _ = shared.events_tx.send(ChatEvent::UnsentNextTurns {
                session_id,
                prompts: vec![returned.text],
            });
        }
    }
}

fn apply_session_snapshot(shared: &Arc<RemoteShared>, snap: SessionSnapshot) {
    let running = snap.phase.running();
    shared
        .busy
        .store(running || snap.retained.is_some(), Ordering::Release);
    *shared.followups.lock().unwrap() = snap.followups;
    *shared.steering.lock().unwrap() = snap.steering;
    let confirmations_changed = {
        let mut pending = shared.pending_confirmations.lock().unwrap();
        if *pending != snap.pending_confirmations {
            *pending = snap.pending_confirmations.clone();
            true
        } else {
            false
        }
    };
    if confirmations_changed {
        let _ = shared
            .events_tx
            .send(ChatEvent::ToolConfirmations(snap.pending_confirmations));
    }

    if let Some(inv_dto) = &snap.active_invocation {
        let inv = from_invocation_dto(inv_dto);
        if running {
            emit_submitted_once(
                shared,
                from_session_dto(snap.session.clone()),
                inv.clone(),
                snap.active_prompt.clone().unwrap_or_default(),
            );
            if !snap.preview.segments.is_empty() || !snap.preview.subagents.is_empty() {
                let frame = {
                    let mut preview = shared.preview.lock().unwrap();
                    preview.load_snapshot(&snap.preview);
                    preview.frame.clone()
                };
                let _ = shared.events_tx.send(ChatEvent::Preview {
                    invocation: inv.clone(),
                    preview: frame,
                });
            }
            if snap.compacting {
                let _ = shared.events_tx.send(ChatEvent::Compacting {
                    invocation: inv,
                    active: true,
                });
            }
        }
    }
    if let Some(retained) = snap.retained {
        let inv = from_invocation_dto(&retained.invocation);
        *shared.active_invocation.lock().unwrap() = Some(inv.clone());
        let parsed_result = retained
            .result
            .and_then(|v| serde_json::from_value::<mf_chat::ConversationResult>(v).ok());
        let _ = shared.events_tx.send(ChatEvent::RemoteFinished {
            invocation: inv,
            phase: snap.phase,
            detail: snap.detail.clone(),
            notice: Some("Result not saved. Ctrl+P to save or discard it".into()),
            diagnostics: retained.diagnostics,
            result: parsed_result,
            saved: false,
            retained: true,
            stderr: String::new(),
            capture_error: None,
        });
    }
    for returned in snap.returned {
        emit_returned_input(shared, snap.session.id.clone(), returned);
    }
}

fn fetch_display_page_with_tokens_sync(
    shared: &Arc<RemoteShared>,
    session_id: &str,
    range: Range<i64>,
) -> Result<(display::Page, Option<u64>), ChatError> {
    let reply = shared
        .runtime
        .block_on(shared.http.display_page(session_id, range.start, range.end))
        .map_err(|error| remote_chat_error(error.to_string()))?;
    let context_tokens = reply.context_tokens;
    Ok((convert_display_page(shared, reply)?, context_tokens))
}

fn fetch_display_page_sync(
    shared: &Arc<RemoteShared>,
    session_id: &str,
    range: Range<i64>,
) -> Result<display::Page, ChatError> {
    fetch_display_page_with_tokens_sync(shared, session_id, range).map(|(page, _)| page)
}

fn fetch_agent_run_page_sync(
    shared: &Arc<RemoteShared>,
    run_id: &str,
    range: Range<i64>,
) -> Result<AgentRunPage, ChatError> {
    let reply = shared
        .runtime
        .block_on(shared.http.agent_run_page(run_id, range.start, range.end))
        .map_err(|error| remote_chat_error(error.to_string()))?;
    convert_agent_run_page(shared, reply)
}

fn store_client_text(shared: &RemoteShared, value: String) -> Text {
    if value.is_empty() {
        return Text::default();
    }
    if let Some(store) = shared.fragments.lock().unwrap().as_ref()
        && let Ok(handle) = store.append(&Text::default(), &value)
    {
        return handle;
    }
    Text::inline(value)
}

fn convert_display_page(
    shared: &RemoteShared,
    reply: DisplayPageReply,
) -> Result<display::Page, ChatError> {
    let mut messages = Vec::with_capacity(reply.messages.len());
    for rec in reply.messages {
        messages.push(convert_display_record(shared, rec));
    }
    Ok(display::Page {
        range: reply.range_start..reply.range_end,
        messages,
    })
}

fn convert_display_record(shared: &RemoteShared, rec: DisplayRecordDto) -> display::Record {
    let message = convert_display_message(shared, rec.message);
    let unfinished = rec
        .unfinished
        .into_iter()
        .map(|s| Arc::new(convert_preview_segment(shared, s)))
        .collect();
    let usages = rec.usages.map(|list| {
        list.into_iter()
            .filter_map(|v| serde_json::from_value::<CallUsage>(v).ok())
            .collect()
    });
    display::Record {
        id: Arc::from(rec.id),
        turn_id: rec.turn_id,
        sequence: rec.sequence,
        message,
        turn_state: rec.turn_state,
        ends_turn: rec.ends_turn,
        unfinished,
        usages,
        compaction: rec.compaction.map(from_compaction_dto),
        subagents: rec
            .subagents
            .iter()
            .map(from_agent_run_summary_dto)
            .collect(),
    }
}

fn convert_display_message(shared: &RemoteShared, msg: DisplayMessageDto) -> display::Message {
    match msg {
        DisplayMessageDto::User { content, placement } => display::Message::User {
            content: store_client_text(shared, content),
            placement: from_placement_dto(placement),
        },
        DisplayMessageDto::System { content } => {
            display::Message::System(store_client_text(shared, content))
        }
        DisplayMessageDto::Assistant { content, tools } => display::Message::Assistant {
            content: store_client_text(shared, content),
            tools: tools
                .into_iter()
                .map(|tool| display::Tool {
                    id: tool.id,
                    name: tool.name,
                    arguments: store_client_text(shared, tool.arguments),
                })
                .collect(),
        },
        DisplayMessageDto::ToolResult { id, content, bytes } => display::Message::ToolResult {
            id,
            content: store_client_text(shared, content),
            bytes,
        },
    }
}

fn convert_preview_segment(shared: &RemoteShared, seg: PreviewSegmentDto) -> PreviewSegment {
    let text = store_client_text(shared, seg.text);
    let (tool, output) = match seg.tool {
        Some(t) if t.output => (
            None,
            Some(mf_chat::ToolOutputContext {
                model_call_id: seg.model_call_id.clone(),
                tool_call_id: t.id.unwrap_or_default(),
                name: t.name.unwrap_or_default(),
            }),
        ),
        Some(t) => (
            Some(ToolCallPreview {
                index: t.index,
                id: t.id,
                name: t.name,
            }),
            None,
        ),
        None => (None, None),
    };
    PreviewSegment {
        model_call_id: seg.model_call_id,
        text,
        tool,
        output,
    }
}

fn convert_agent_run_page(
    shared: &RemoteShared,
    reply: AgentRunPageReply,
) -> Result<AgentRunPage, ChatError> {
    let messages = reply
        .messages
        .into_iter()
        .map(|m: AgentRunMessageDto| AgentRunRecord {
            id: Arc::from(m.id),
            run_id: m.run_id,
            sequence: m.sequence,
            message: convert_display_message(shared, m.message),
        })
        .collect();
    let unfinished = reply
        .unfinished
        .into_iter()
        .map(|seg| {
            let converted = convert_preview_segment(shared, seg);
            AgentRunDraft {
                model_call_id: converted.model_call_id,
                text: converted.text,
                tool: converted.tool,
                output: converted.output,
            }
        })
        .collect();
    let usages = reply
        .usages
        .into_iter()
        .filter_map(|v| serde_json::from_value::<CallUsage>(v).ok())
        .collect();
    Ok(AgentRunPage {
        run: from_agent_run_summary_dto(&reply.run),
        range: reply.range_start..reply.range_end,
        messages,
        children: reply
            .children
            .iter()
            .map(from_agent_run_summary_dto)
            .collect(),
        unfinished,
        usages,
    })
}

fn from_session_dto(s: SessionInfo) -> Session {
    Session {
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

fn from_invocation_dto(i: &InvocationInfo) -> Invocation {
    Invocation {
        session_id: i.session_id.clone(),
        turn_id: i.turn_id.clone(),
        call_id: i.call_id.clone(),
    }
}

fn from_placement_dto(p: UserPlacementDto) -> UserPlacement {
    match p {
        UserPlacementDto::Prompt => UserPlacement::Prompt,
        UserPlacementDto::Steering => UserPlacement::Steering,
        UserPlacementDto::Queued => UserPlacement::Queued,
    }
}

fn from_compaction_dto(c: CompactionStatusDto) -> CompactionStatus {
    match c {
        CompactionStatusDto::Attempted => CompactionStatus::Attempted,
        CompactionStatusDto::Failed => CompactionStatus::Failed,
        CompactionStatusDto::Checkpoint { tokens_before } => {
            CompactionStatus::Checkpoint { tokens_before }
        }
    }
}

fn from_agent_run_summary_dto(r: &AgentRunSummaryDto) -> AgentRunSummary {
    AgentRunSummary {
        id: r.id.clone(),
        turn_id: r.turn_id.clone(),
        parent_run_id: r.parent_run_id.clone(),
        parent_model_call_id: r.parent_model_call_id.clone(),
        parent_tool_call_id: r.parent_tool_call_id.clone(),
        agent_name: r.agent_name.clone(),
        model: r.model.clone(),
        depth: r.depth,
        state: r.state.clone(),
        started_at: r.started_at,
        finished_at: r.finished_at,
        duration_ms: r.duration_ms,
        error: r.error.clone(),
        message_count: r.message_count,
        assistant_rounds: r.assistant_rounds,
        tool_call_count: r.tool_call_count,
        child_run_count: r.child_run_count,
        input_tokens: r.input_tokens,
        output_tokens: r.output_tokens,
        total_tokens: r.total_tokens,
        llm_calls: r.llm_calls,
    }
}

fn from_live_subagent_dto(r: &LiveSubAgentRunDto) -> LiveSubAgentRun {
    LiveSubAgentRun {
        call_path: r
            .call_path
            .iter()
            .map(|f| AgentCallFrame {
                model_call_id: f.model_call_id.clone(),
                tool_call_id: f.tool_call_id.clone(),
                name: f.name.clone(),
            })
            .collect(),
        call_path_key: r.call_path_key.clone(),
        parent_call_path_key: r.parent_call_path_key.clone(),
        parent_tool_call_id: r.parent_tool_call_id.clone(),
        agent_name: r.agent_name.clone(),
        model: r.model.clone(),
        state: r.state.clone(),
        started_at: r.started_at,
        finished_at: r.finished_at,
        duration_ms: r.duration_ms,
        error: r.error.clone(),
        messages: r
            .messages
            .iter()
            .filter_map(|v| serde_json::from_value::<ChatMessage>(v.clone()).ok())
            .collect(),
        active_text: r.active_text.clone(),
        active_tool_name: r.active_tool_name.clone(),
        active_tool_output: r.active_tool_output.clone(),
        assistant_rounds: r.assistant_rounds,
        tool_call_count: r.tool_call_count,
        input_tokens: r.input_tokens,
        output_tokens: r.output_tokens,
        total_tokens: r.total_tokens,
        llm_calls: r.llm_calls,
    }
}

fn remote_chat_error(message: String) -> ChatError {
    mf_chat::CaptureSnafu { message }.build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::RemoteEndpoint;
    use http_body_util::{BodyExt, Full};
    use hyper::{
        Request, Response, StatusCode,
        body::{Bytes, Incoming},
        header::CONTENT_TYPE,
        server::conn::http1,
        service::service_fn,
    };
    use hyper_util::rt::TokioIo;
    use mf_chat::{
        SubAgentEvent, SubAgentEventEnvelope, SubAgentRunStarted, TextDelta, ToolCallDelta,
        ToolOutputContext, ToolOutputUpdate,
    };
    use mf_protocol::{
        ErrorCode, ErrorReply, ObservationRunInfo, PROTOCOL_VERSION, ReloadReply, ServerMode,
        chat::{
            AgentCallFrameDto, ChatServerInfo, DisplayToolDto, ModelInfoDto, ModelsListReply,
            QueueInputReply, RetainedSummary, SelectModelReply, SessionEventEnvelope,
            SessionListReply, SessionPhase, SteerInputReply, ToolCallPreviewDto, ToolExecutionDto,
            ToolExecutionPhaseDto, WithdrawReply,
        },
    };
    use std::{collections::BTreeMap, sync::atomic::AtomicUsize, time::Instant};

    fn sample_description() -> WorkflowDescription {
        crate::test_support::sample_manifest()
            .descriptor
            .description
    }

    fn sample_server_info(supports_steering: bool, supports_model_selection: bool) -> ServerInfo {
        ServerInfo {
            protocol_version: PROTOCOL_VERSION,
            mode: ServerMode::Chat,
            workflow_name: "demo-chat".into(),
            workflow_id: "wf-demo".into(),
            description: serde_json::to_value(sample_description()).unwrap(),
            workflow: None,
            chat: Some(ChatServerInfo {
                profile: "default".into(),
                supports_steering,
                supports_tool_confirmation: false,
                supports_model_selection,
                active_model: Some("gpt-test".into()),
                active_context_window: Some(128_000),
                loading_default_model: false,
            }),
            flows: None,
        }
    }

    fn sample_session_info(id: &str, next_sequence: i64) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            profile: "default".into(),
            title: format!("Session {id}"),
            title_source: "user".into(),
            title_revision: 1,
            system: Some("sys".into()),
            archived: false,
            created_at: 100,
            updated_at: 200,
            next_sequence,
            context_revision: 1,
        }
    }

    fn sample_invocation_info(session_id: &str, turn_id: &str, call_id: &str) -> InvocationInfo {
        InvocationInfo {
            session_id: session_id.into(),
            turn_id: turn_id.into(),
            call_id: call_id.into(),
        }
    }

    fn sample_snapshot(session_id: &str, phase: SessionPhase) -> SessionSnapshot {
        SessionSnapshot {
            session: sample_session_info(session_id, 2),
            flow: None,
            revision: 1,
            event_seq: 1,
            history_version: 1,
            phase,
            active_invocation: None,
            active_prompt: None,
            active_placement: None,
            elapsed_ms: None,
            compacting: false,
            can_steer: true,
            context_tokens: Some(512),
            detail: None,
            preview: LivePreviewSnapshot::default(),
            retained: None,
            followups: Vec::new(),
            steering: Vec::new(),
            returned: Vec::new(),
            observation: None,
            tool_executions: BTreeMap::new(),
            pending_confirmations: Vec::new(),
        }
    }

    fn sample_agent_run_summary_dto(id: &str) -> AgentRunSummaryDto {
        AgentRunSummaryDto {
            id: id.into(),
            turn_id: "turn-1".into(),
            parent_run_id: Some("parent-run".into()),
            parent_model_call_id: "mc-1".into(),
            parent_tool_call_id: "tc-1".into(),
            agent_name: "helper".into(),
            model: Some("gpt-test".into()),
            depth: 1,
            state: "succeeded".into(),
            started_at: 1000,
            finished_at: Some(2000),
            duration_ms: Some(1000),
            error: None,
            message_count: 3,
            assistant_rounds: 1,
            tool_call_count: 1,
            child_run_count: 0,
            input_tokens: 10,
            output_tokens: 20,
            total_tokens: 30,
            llm_calls: 1,
        }
    }

    fn sample_live_subagent_dto() -> LiveSubAgentRunDto {
        LiveSubAgentRunDto {
            call_path: vec![AgentCallFrameDto {
                model_call_id: "mc-1".into(),
                tool_call_id: "tc-1".into(),
                name: "helper".into(),
            }],
            call_path_key: "key-1".into(),
            parent_call_path_key: None,
            parent_tool_call_id: "tc-1".into(),
            agent_name: "helper".into(),
            model: Some("gpt-test".into()),
            state: "running".into(),
            started_at: Some(1000),
            finished_at: None,
            duration_ms: None,
            error: None,
            messages: vec![
                serde_json::json!({"role": "assistant", "content": "working"}),
                serde_json::json!({"invalid": true}),
            ],
            active_text: "partial".into(),
            active_tool_name: Some("shell".into()),
            active_tool_output: Some("out".into()),
            assistant_rounds: 1,
            tool_call_count: 1,
            input_tokens: 5,
            output_tokens: 6,
            total_tokens: 11,
            llm_calls: 1,
        }
    }

    fn sample_display_page_reply() -> DisplayPageReply {
        let usage = serde_json::json!({
            "call_id": "mc-1",
            "model": "gpt-test",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        });
        DisplayPageReply {
            range_start: 0,
            range_end: 4,
            next_sequence: 4,
            context_tokens: Some(420),
            messages: vec![
                DisplayRecordDto {
                    id: "r0".into(),
                    turn_id: "t1".into(),
                    sequence: 0,
                    turn_state: "committed".into(),
                    ends_turn: false,
                    message: DisplayMessageDto::System {
                        content: "system prompt".into(),
                    },
                    unfinished: Vec::new(),
                    usages: None,
                    footer: None,
                    compaction: Some(CompactionStatusDto::Attempted),
                    subagents: Vec::new(),
                },
                DisplayRecordDto {
                    id: "r1".into(),
                    turn_id: "t1".into(),
                    sequence: 1,
                    turn_state: "committed".into(),
                    ends_turn: false,
                    message: DisplayMessageDto::User {
                        content: "hello".into(),
                        placement: UserPlacementDto::Prompt,
                    },
                    unfinished: Vec::new(),
                    usages: None,
                    footer: None,
                    compaction: None,
                    subagents: Vec::new(),
                },
                DisplayRecordDto {
                    id: "r2".into(),
                    turn_id: "t1".into(),
                    sequence: 2,
                    turn_state: "committed".into(),
                    ends_turn: false,
                    message: DisplayMessageDto::Assistant {
                        content: "calling tool".into(),
                        tools: vec![DisplayToolDto {
                            id: "tc-1".into(),
                            name: "echo".into(),
                            arguments: "{\"x\":1}".into(),
                        }],
                    },
                    unfinished: Vec::new(),
                    usages: None,
                    footer: None,
                    compaction: None,
                    subagents: Vec::new(),
                },
                DisplayRecordDto {
                    id: "r3".into(),
                    turn_id: "t1".into(),
                    sequence: 3,
                    turn_state: "committed".into(),
                    ends_turn: true,
                    message: DisplayMessageDto::ToolResult {
                        id: "tc-1".into(),
                        content: "ok".into(),
                        bytes: 2,
                    },
                    unfinished: vec![
                        PreviewSegmentDto {
                            model_call_id: "mc-1".into(),
                            tool: None,
                            text: "draft".into(),
                        },
                        PreviewSegmentDto {
                            model_call_id: "mc-1".into(),
                            tool: Some(ToolCallPreviewDto {
                                index: 0,
                                id: Some("tc-2".into()),
                                name: Some("run".into()),
                                output: false,
                            }),
                            text: "{}".into(),
                        },
                        PreviewSegmentDto {
                            model_call_id: "mc-1".into(),
                            tool: Some(ToolCallPreviewDto {
                                index: 0,
                                id: Some("tc-2".into()),
                                name: Some("run".into()),
                                output: true,
                            }),
                            text: "stdout".into(),
                        },
                    ],
                    usages: Some(vec![usage, serde_json::json!({"bad": true})]),
                    footer: None,
                    compaction: Some(CompactionStatusDto::Checkpoint {
                        tokens_before: Some(900),
                    }),
                    subagents: vec![sample_agent_run_summary_dto("sub-1")],
                },
            ],
        }
    }

    fn sample_agent_run_page_reply(run_id: &str) -> AgentRunPageReply {
        let usage = serde_json::json!({
            "call_id": "mc-sub",
            "model": "gpt-test",
            "usage": {"input_tokens": 3, "output_tokens": 4}
        });
        AgentRunPageReply {
            run: sample_agent_run_summary_dto(run_id),
            range_start: 0,
            range_end: 2,
            messages: vec![
                AgentRunMessageDto {
                    id: "m1".into(),
                    run_id: run_id.into(),
                    sequence: 0,
                    message: DisplayMessageDto::User {
                        content: "sub task".into(),
                        placement: UserPlacementDto::Queued,
                    },
                },
                AgentRunMessageDto {
                    id: "m2".into(),
                    run_id: run_id.into(),
                    sequence: 1,
                    message: DisplayMessageDto::Assistant {
                        content: "sub answer".into(),
                        tools: Vec::new(),
                    },
                },
            ],
            unfinished: vec![
                PreviewSegmentDto {
                    model_call_id: "mc-sub".into(),
                    tool: None,
                    text: "streaming".into(),
                },
                PreviewSegmentDto {
                    model_call_id: "mc-sub".into(),
                    tool: Some(ToolCallPreviewDto {
                        index: 1,
                        id: Some("tc-sub".into()),
                        name: Some("grep".into()),
                        output: true,
                    }),
                    text: "match".into(),
                },
            ],
            usages: vec![usage, serde_json::json!(123)],
            children: vec![sample_agent_run_summary_dto("child-1")],
        }
    }

    fn err_json(message: &str) -> (StatusCode, String) {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::to_string(&ErrorReply {
                code: ErrorCode::Internal,
                message: message.into(),
            })
            .unwrap(),
        )
    }

    struct MockHttpServer {
        endpoint: RemoteEndpoint,
        stop: Option<tokio::sync::oneshot::Sender<()>>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl MockHttpServer {
        fn start(
            handler: impl Fn(&str, &str, &[u8]) -> (StatusCode, String) + Send + Sync + 'static,
        ) -> Self {
            let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            std_listener.set_nonblocking(true).unwrap();
            let addr = std_listener.local_addr().unwrap();
            let handler = Arc::new(handler);
            let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
            let thread = thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async move {
                    let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
                    loop {
                        tokio::select! {
                            _ = &mut stop_rx => break,
                            accepted = listener.accept() => {
                                let Ok((stream, _)) = accepted else { break; };
                                let handler = Arc::clone(&handler);
                                tokio::spawn(async move {
                                    let service = service_fn(move |req: Request<Incoming>| {
                                        let handler = Arc::clone(&handler);
                                        async move {
                                            let method = req.method().as_str().to_owned();
                                            let uri = req
                                                .uri()
                                                .path_and_query()
                                                .map(|pq| pq.as_str().to_owned())
                                                .unwrap_or_else(|| req.uri().path().to_owned());
                                            let body = req
                                                .into_body()
                                                .collect()
                                                .await
                                                .map(|c| c.to_bytes())
                                                .unwrap_or_default();
                                            let (status, payload) = handler(&method, &uri, &body);
                                            Ok::<_, std::convert::Infallible>(
                                                Response::builder()
                                                    .status(status)
                                                    .header(CONTENT_TYPE, "application/json")
                                                    .body(Full::new(Bytes::from(payload)))
                                                    .unwrap(),
                                            )
                                        }
                                    });
                                    let _ = http1::Builder::new()
                                        .serve_connection(TokioIo::new(stream), service)
                                        .await;
                                });
                            }
                        }
                    }
                });
            });
            Self {
                endpoint: RemoteEndpoint::parse(&format!("http://{addr}")).unwrap(),
                stop: Some(stop_tx),
                thread: Some(thread),
            }
        }

        fn config(&self) -> RemoteConfig {
            RemoteConfig {
                endpoint: self.endpoint.clone(),
                token: None,
                observe: true,
            }
        }
    }

    impl Drop for MockHttpServer {
        fn drop(&mut self) {
            if let Some(tx) = self.stop.take() {
                let _ = tx.send(());
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    fn next_non_connection_event(controller: &RemoteChatController) -> ChatEvent {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(event) = controller.try_event() {
                if matches!(event, ChatEvent::Connection(_)) {
                    continue;
                }
                return event;
            }
            assert!(Instant::now() < deadline, "timed out waiting for ChatEvent");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn client_preview_handles_inline_fallback_snapshots_and_all_delta_kinds() {
        let mut preview = ClientPreview::default();
        // Before reset(), fragments is None so inline fallback paths run.
        let inline = preview.text_handle("hello");
        assert_eq!(inline.load().unwrap(), "hello");
        let appended = preview.append_text(&inline, " world");
        assert_eq!(appended.load().unwrap(), "hello world");

        // load_snapshot populates text, tool call, tool output segments, and subagents.
        let snap = LivePreviewSnapshot {
            invocation: Some(sample_invocation_info("s1", "t1", "c1")),
            segments: vec![
                PreviewSegmentDto {
                    model_call_id: "mc-1".into(),
                    tool: None,
                    text: "intro".into(),
                },
                PreviewSegmentDto {
                    model_call_id: "mc-1".into(),
                    tool: Some(ToolCallPreviewDto {
                        index: 0,
                        id: Some("tc-1".into()),
                        name: Some("bash".into()),
                        output: false,
                    }),
                    text: "{\"cmd\":\"ls\"}".into(),
                },
                PreviewSegmentDto {
                    model_call_id: "mc-1".into(),
                    tool: Some(ToolCallPreviewDto {
                        index: 0,
                        id: Some("tc-1".into()),
                        name: Some("bash".into()),
                        output: true,
                    }),
                    text: "file.txt".into(),
                },
            ],
            subagents: vec![sample_live_subagent_dto()],
            warning: None,
            incomplete: true,
            revision: 3,
        };
        preview.load_snapshot(&snap);
        assert!(preview.frame.incomplete);
        assert_eq!(preview.frame.segments.len(), 3);
        assert_eq!(preview.frame.segments[0].text.load().unwrap(), "intro");
        assert_eq!(
            preview.frame.segments[1]
                .tool
                .as_ref()
                .and_then(|t| t.name.as_deref()),
            Some("bash")
        );
        assert_eq!(
            preview.frame.segments[2]
                .output
                .as_ref()
                .map(|o| o.tool_call_id.as_str()),
            Some("tc-1")
        );
        assert_eq!(preview.frame.subagent_order, vec!["key-1".to_owned()]);
        assert_eq!(preview.frame.subagents["key-1"].messages.len(), 1);

        // apply_delta with a different invocation resets the preview.
        let inv2 = Invocation {
            session_id: "s1".into(),
            turn_id: "t2".into(),
            call_id: "c2".into(),
        };
        preview.apply_delta(
            &inv2,
            &PreviewDelta::Text {
                delta: TextDelta {
                    model_call_id: "mc-2".into(),
                    text: "part1".into(),
                },
            },
        );
        assert_eq!(preview.frame.invocation.as_ref(), Some(&inv2));
        assert_eq!(preview.frame.segments.len(), 1);

        // Appending text to the same model_call_id merges into the existing segment.
        preview.apply_delta(
            &inv2,
            &PreviewDelta::Text {
                delta: TextDelta {
                    model_call_id: "mc-2".into(),
                    text: "+part2".into(),
                },
            },
        );
        assert_eq!(preview.frame.segments.len(), 1);
        assert_eq!(
            preview.frame.segments[0].text.load().unwrap(),
            "part1+part2"
        );

        // ToolCall delta creation + subsequent append preserving existing id/name.
        preview.apply_delta(
            &inv2,
            &PreviewDelta::ToolCall {
                delta: ToolCallDelta {
                    model_call_id: "mc-2".into(),
                    index: 0,
                    arguments: "{\"a\":1".into(),
                    id: Some("tc-2".into()),
                    name: Some("calc".into()),
                },
            },
        );
        preview.apply_delta(
            &inv2,
            &PreviewDelta::ToolCall {
                delta: ToolCallDelta {
                    model_call_id: "mc-2".into(),
                    index: 0,
                    arguments: ",\"b\":2}".into(),
                    id: None,
                    name: None,
                },
            },
        );
        assert_eq!(preview.frame.segments.len(), 2);
        assert_eq!(
            preview.frame.segments[1].text.load().unwrap(),
            "{\"a\":1,\"b\":2}"
        );
        let tool = preview.frame.segments[1].tool.as_ref().unwrap();
        assert_eq!(tool.id.as_deref(), Some("tc-2"));
        assert_eq!(tool.name.as_deref(), Some("calc"));

        // ToolOutput delta creates and then replaces the matching output snapshot.
        let ctx = ToolOutputContext {
            model_call_id: "mc-2".into(),
            tool_call_id: "tc-2".into(),
            name: "calc".into(),
        };
        preview.apply_delta(
            &inv2,
            &PreviewDelta::ToolOutput {
                delta: ToolOutputUpdate {
                    context: ctx.clone(),
                    value: "step1".into(),
                },
            },
        );
        preview.apply_delta(
            &inv2,
            &PreviewDelta::ToolOutput {
                delta: ToolOutputUpdate {
                    context: ctx,
                    value: "step2".into(),
                },
            },
        );
        assert_eq!(preview.frame.segments.len(), 3);
        assert_eq!(preview.frame.segments[2].text.load().unwrap(), "step2");

        // SubAgent delta updates subagent tracking.
        preview.apply_delta(
            &inv2,
            &PreviewDelta::SubAgent {
                delta: SubAgentEventEnvelope {
                    call_path: vec![AgentCallFrame {
                        model_call_id: "mc-2".into(),
                        tool_call_id: "tc-2".into(),
                        name: "worker".into(),
                    }],
                    event: SubAgentEvent::RunStarted {
                        data: SubAgentRunStarted {
                            agent_name: "worker".into(),
                            model: Some("gpt-test".into()),
                            started_at: Some(500),
                        },
                    },
                },
            },
        );
        assert_eq!(preview.frame.subagents.len(), 1);
    }

    #[test]
    fn dto_conversion_helpers_cover_all_variants_and_inline_text_fallback() {
        assert_eq!(
            from_compaction_dto(CompactionStatusDto::Attempted),
            CompactionStatus::Attempted
        );
        assert_eq!(
            from_compaction_dto(CompactionStatusDto::Failed),
            CompactionStatus::Failed
        );
        assert_eq!(
            from_compaction_dto(CompactionStatusDto::Checkpoint {
                tokens_before: Some(1234),
            }),
            CompactionStatus::Checkpoint {
                tokens_before: Some(1234),
            }
        );
        assert_eq!(
            from_placement_dto(UserPlacementDto::Prompt),
            UserPlacement::Prompt
        );
        assert_eq!(
            from_placement_dto(UserPlacementDto::Steering),
            UserPlacement::Steering
        );
        assert_eq!(
            from_placement_dto(UserPlacementDto::Queued),
            UserPlacement::Queued
        );

        let err = remote_chat_error("remote failed".into());
        assert!(err.to_string().contains("remote failed"));

        let server = MockHttpServer::start(|_, _, _| err_json("unused"));
        let controller = RemoteChatController::connect(
            server.config(),
            &sample_server_info(true, true),
            AttachMode::LocalEmbedded,
            None,
        )
        .unwrap();

        // Force fragments = None to verify inline fallback in store_client_text.
        *controller.shared.fragments.lock().unwrap() = None;
        assert_eq!(
            store_client_text(&controller.shared, String::new())
                .load()
                .unwrap(),
            ""
        );
        assert_eq!(
            store_client_text(&controller.shared, "inline-text".into())
                .load()
                .unwrap(),
            "inline-text"
        );

        let page = convert_display_page(&controller.shared, sample_display_page_reply()).unwrap();
        assert_eq!(page.range, 0..4);
        assert_eq!(page.messages.len(), 4);
        assert!(matches!(
            page.messages[0].message,
            display::Message::System(_)
        ));
        assert_eq!(
            page.messages[0].compaction,
            Some(CompactionStatus::Attempted)
        );
        assert_eq!(
            page.messages[3].compaction,
            Some(CompactionStatus::Checkpoint {
                tokens_before: Some(900),
            })
        );
        assert_eq!(page.messages[3].unfinished.len(), 3);
        assert_eq!(page.messages[3].usages.as_ref().map(Vec::len), Some(1));
        assert_eq!(page.messages[3].subagents.len(), 1);
        assert_eq!(page.messages[3].subagents[0].agent_name, "helper");

        let sub_page =
            convert_agent_run_page(&controller.shared, sample_agent_run_page_reply("sub-run-1"))
                .unwrap();
        assert_eq!(sub_page.run.id, "sub-run-1");
        assert_eq!(sub_page.range, 0..2);
        assert_eq!(sub_page.messages.len(), 2);
        assert_eq!(sub_page.unfinished.len(), 2);
        assert!(sub_page.unfinished[1].output.is_some());
        assert_eq!(sub_page.usages.len(), 1);
        assert_eq!(sub_page.children.len(), 1);

        let live_sub = from_live_subagent_dto(&sample_live_subagent_dto());
        assert_eq!(live_sub.call_path.len(), 1);
        assert_eq!(live_sub.messages.len(), 1);
        assert_eq!(live_sub.active_tool_name.as_deref(), Some("shell"));

        controller.close().unwrap();
    }

    #[test]
    fn connect_validates_server_info_and_loads_initial_session() {
        let server = MockHttpServer::start(|method, uri, _| {
            if method == "GET" && uri == "/api/v1/sessions/init-s/state" {
                return (
                    StatusCode::OK,
                    serde_json::to_string(&sample_snapshot("init-s", SessionPhase::Ready)).unwrap(),
                );
            }
            if method == "GET" && uri.starts_with("/api/v1/sessions/init-s/messages") {
                return (
                    StatusCode::OK,
                    serde_json::to_string(&sample_display_page_reply()).unwrap(),
                );
            }
            err_json("not found")
        });

        // Invalid workflow description is rejected.
        let mut bad_desc = sample_server_info(false, false);
        bad_desc.description = serde_json::json!("invalid");
        let err = RemoteChatController::connect(
            server.config(),
            &bad_desc,
            AttachMode::RemoteAttach,
            None,
        )
        .err()
        .expect("invalid description should fail");
        assert!(matches!(err, ChatRunError::Remote { .. }));

        // Server without chat metadata is rejected.
        let mut no_chat = sample_server_info(false, false);
        no_chat.chat = None;
        let err = RemoteChatController::connect(
            server.config(),
            &no_chat,
            AttachMode::RemoteAttach,
            None,
        )
        .err()
        .expect("missing chat info should fail");
        assert!(matches!(err, ChatRunError::Remote { .. }));

        // Valid connection with initial_session dispatches Load and exposes getters.
        let controller = RemoteChatController::connect(
            server.config(),
            &sample_server_info(true, false),
            AttachMode::RemoteAttach,
            Some("init-s".into()),
        )
        .unwrap();
        assert_eq!(controller.attach_mode(), AttachMode::RemoteAttach);
        assert!(controller.endpoint_label().starts_with("127.0.0.1:"));
        let _ = controller.connection_state();
        assert!(controller.supports_steering());
        assert!(!controller.supports_model_selection());
        assert_eq!(controller.initial_model(), Some("gpt-test"));
        assert_eq!(controller.initial_context_window(), Some(128_000));
        assert!(!controller.loading_default_model());
        assert!(!controller.busy());

        match next_non_connection_event(&controller) {
            ChatEvent::Loaded {
                session,
                page,
                context_tokens,
            } => {
                assert_eq!(session.id, "init-s");
                assert_eq!(page.messages.len(), 4);
                assert_eq!(context_tokens, Some(512));
            }
            other => panic!("expected Loaded, got {:?}", std::mem::discriminant(&other)),
        }

        controller.close().unwrap();
    }

    #[test]
    fn sync_rpcs_reload_cancel_and_fetchers_cover_success_and_error_paths() {
        let fail_requests = Arc::new(AtomicBool::new(false));
        let queue_reload = Arc::new(AtomicBool::new(false));
        let cancel_count = Arc::new(AtomicUsize::new(0));

        let fail_flag = Arc::clone(&fail_requests);
        let reload_flag = Arc::clone(&queue_reload);
        let cancels = Arc::clone(&cancel_count);

        let server = MockHttpServer::start(move |method, uri, _| {
            if fail_flag.load(Ordering::Acquire) {
                return err_json("forced failure");
            }
            if method == "POST" && uri == "/api/v1/sessions/s1/queue" {
                let mut snap = sample_snapshot("s1", SessionPhase::Running);
                snap.followups.push(PendingEntry {
                    id: 1,
                    text: "next msg".into(),
                    preview: "next msg".into(),
                    is_reload: false,
                });
                return (
                    StatusCode::OK,
                    serde_json::to_string(&QueueInputReply {
                        id: 1,
                        snapshot: Box::new(snap),
                    })
                    .unwrap(),
                );
            }
            if method == "DELETE" && uri == "/api/v1/sessions/s1/queue" {
                return (
                    StatusCode::OK,
                    serde_json::to_string(&WithdrawReply {
                        text: Some("next msg".into()),
                        snapshot: Box::new(sample_snapshot("s1", SessionPhase::Running)),
                    })
                    .unwrap(),
                );
            }
            if method == "POST" && uri == "/api/v1/sessions/s1/steer" {
                let mut snap = sample_snapshot("s1", SessionPhase::Running);
                snap.steering.push(PendingEntry {
                    id: 2,
                    text: "steer msg".into(),
                    preview: "steer msg".into(),
                    is_reload: false,
                });
                return (
                    StatusCode::OK,
                    serde_json::to_string(&SteerInputReply {
                        id: 2,
                        snapshot: Box::new(snap),
                    })
                    .unwrap(),
                );
            }
            if method == "DELETE" && uri == "/api/v1/sessions/s1/steer" {
                return (
                    StatusCode::OK,
                    serde_json::to_string(&WithdrawReply {
                        text: Some("steer msg".into()),
                        snapshot: Box::new(sample_snapshot("s1", SessionPhase::Running)),
                    })
                    .unwrap(),
                );
            }
            if method == "POST" && uri == "/api/v1/sessions/s1/confirmations/confirm-1" {
                return (
                    StatusCode::OK,
                    serde_json::to_string(&mf_protocol::chat::RespondToolConfirmationReply {
                        snapshot: Box::new(sample_snapshot("s1", SessionPhase::Running)),
                    })
                    .unwrap(),
                );
            }
            if method == "POST" && uri.starts_with("/api/v1/reload") {
                let disposition = if reload_flag.load(Ordering::Acquire) {
                    WireReloadDisposition::Queued { id: Some(7) }
                } else {
                    WireReloadDisposition::Completed
                };
                return (
                    StatusCode::OK,
                    serde_json::to_string(&ReloadReply {
                        disposition,
                        server: None,
                        warning: None,
                    })
                    .unwrap(),
                );
            }
            if method == "POST" && uri == "/api/v1/sessions/s1/cancel" {
                cancels.fetch_add(1, Ordering::Release);
                return (
                    StatusCode::OK,
                    serde_json::to_string(&sample_snapshot("s1", SessionPhase::Stopping)).unwrap(),
                );
            }
            if method == "GET" && uri.starts_with("/api/v1/sessions/s1/messages") {
                return (
                    StatusCode::OK,
                    serde_json::to_string(&sample_display_page_reply()).unwrap(),
                );
            }
            if method == "GET" && uri.starts_with("/api/v1/agent-runs/run-1") {
                return (
                    StatusCode::OK,
                    serde_json::to_string(&sample_agent_run_page_reply("run-1")).unwrap(),
                );
            }
            err_json("unexpected route")
        });

        let controller = RemoteChatController::connect(
            server.config(),
            &sample_server_info(true, true),
            AttachMode::RemoteAttach,
            None,
        )
        .unwrap();

        // Cancel with no active session is a no-op.
        controller.cancel();

        let inv = Invocation {
            session_id: "s1".into(),
            turn_id: "t1".into(),
            call_id: "c1".into(),
        };
        *controller.shared.active_session.lock().unwrap() = Some("s1".into());
        *controller.shared.active_invocation.lock().unwrap() = Some(inv.clone());

        // Queue + withdraw next turn.
        controller.queue_next("s1", "next msg".into()).unwrap();
        assert_eq!(controller.pending_next_entries("s1").len(), 1);
        assert!(controller.pending_next_entries("other").is_empty());
        assert_eq!(
            controller.withdraw_last_next("s1").as_deref(),
            Some("next msg")
        );

        // Steer + withdraw steering.
        controller.steer(&inv, "steer msg".into()).unwrap();
        assert_eq!(controller.pending_steering_entries(&inv).len(), 1);
        assert!(
            controller
                .pending_steering_entries(&Invocation::new("other"))
                .is_empty()
        );
        assert_eq!(
            controller.withdraw_last_steering(&inv).as_deref(),
            Some("steer msg")
        );

        // Tool confirmation response RPC (success path).
        controller
            .respond_tool_confirmation("s1", "confirm-1", true, "approved".into())
            .unwrap();

        // Reload completed & queued.
        assert_eq!(controller.reload().unwrap(), ReloadDisposition::Started);
        queue_reload.store(true, Ordering::Release);
        assert_eq!(
            controller.reload().unwrap(),
            ReloadDisposition::Queued(None)
        );

        // Cancel with active session dispatches HTTP cancel.
        controller.cancel();
        let deadline = Instant::now() + Duration::from_secs(5);
        while cancel_count.load(Ordering::Acquire) == 0 {
            assert!(Instant::now() < deadline, "cancel never reached server");
            thread::sleep(Duration::from_millis(5));
        }

        // Direct fetchers and background-thread-safe closure fetchers.
        let page = controller.fetch_display_range("s1", 0..4).unwrap();
        assert_eq!(page.messages.len(), 4);
        let history_fetch = controller.history_fetcher("s1", 0..4);
        let fetched = history_fetch().unwrap();
        assert_eq!(fetched.messages.len(), 4);

        let sub = controller.fetch_agent_run_page("run-1", 0..2).unwrap();
        assert_eq!(sub.run.id, "run-1");
        let subagent_fetch = controller.subagent_fetcher("run-1");
        let sub_fetched = subagent_fetch().unwrap();
        assert_eq!(sub_fetched.messages.len(), 2);

        // Error paths when server returns 500.
        fail_requests.store(true, Ordering::Release);
        assert!(matches!(
            controller.queue_next("s1", "fail".into()),
            Err(ChatRunError::Remote { .. })
        ));
        assert!(matches!(
            controller.steer(&inv, "fail".into()),
            Err(ChatRunError::Remote { .. })
        ));
        assert!(matches!(
            controller.respond_tool_confirmation("s1", "confirm-1", false, "deny".into()),
            Err(ChatRunError::Remote { .. })
        ));
        assert!(matches!(
            controller.reload(),
            Err(ChatRunError::Remote { .. })
        ));
        assert!(controller.fetch_display_range("s1", 0..4).is_err());
        assert!(controller.fetch_agent_run_page("run-1", 0..2).is_err());

        controller.close().unwrap();
    }

    #[test]
    fn handle_commands_covers_all_chat_commands_success_and_error_paths() {
        #[derive(Default)]
        struct RouteState {
            fail_all: bool,
            fail_messages: bool,
            submit_queued: bool,
            last_recovery: Option<RecoveryAction>,
        }

        let state = Arc::new(Mutex::new(RouteState::default()));
        let route_state = Arc::clone(&state);

        let server = MockHttpServer::start(move |method, uri, body| {
            let mut st = route_state.lock().unwrap();
            if st.fail_all {
                return err_json("server unavailable");
            }
            if method == "GET" && uri.starts_with("/api/v1/sessions?") {
                return (
                    StatusCode::OK,
                    serde_json::to_string(&SessionListReply {
                        sessions: vec![sample_session_info("s1", 4)],
                        next_after: Some("s1".into()),
                    })
                    .unwrap(),
                );
            }
            if method == "GET" && uri == "/api/v1/sessions/s1/state" {
                return (
                    StatusCode::OK,
                    serde_json::to_string(&sample_snapshot("s1", SessionPhase::Ready)).unwrap(),
                );
            }
            if method == "GET" && uri.starts_with("/api/v1/sessions/s1/messages") {
                if st.fail_messages {
                    return err_json("messages error");
                }
                return (
                    StatusCode::OK,
                    serde_json::to_string(&sample_display_page_reply()).unwrap(),
                );
            }
            if method == "GET" && uri == "/api/v1/models" {
                return (
                    StatusCode::OK,
                    serde_json::to_string(&ModelsListReply {
                        models: vec![ModelInfoDto {
                            id: "gpt-test".into(),
                            context_window: Some(64_000),
                            owned_by: Some("test".into()),
                        }],
                    })
                    .unwrap(),
                );
            }
            if method == "POST" && uri == "/api/v1/models/select" {
                return (
                    StatusCode::OK,
                    serde_json::to_string(&SelectModelReply {
                        model: Some("gpt-test".into()),
                        context_window: Some(64_000),
                        warning: Some("saved".into()),
                    })
                    .unwrap(),
                );
            }
            if method == "POST" && uri == "/api/v1/sessions" {
                return (
                    StatusCode::OK,
                    serde_json::to_string(&sample_session_info("s-new", 0)).unwrap(),
                );
            }
            if method == "POST" && (uri.ends_with("/turns") || uri.ends_with("/retry")) {
                let sid = if uri.contains("/s-new/") {
                    "s-new"
                } else {
                    "s1"
                };
                let mut snap = sample_snapshot(sid, SessionPhase::Running);
                snap.active_prompt = Some("retried prompt".into());
                let reply = if st.submit_queued {
                    snap.followups.push(PendingEntry {
                        id: 9,
                        text: "queued".into(),
                        preview: "queued".into(),
                        is_reload: false,
                    });
                    SubmitTurnReply::Queued {
                        id: 9,
                        snapshot: Box::new(snap),
                    }
                } else {
                    SubmitTurnReply::Started {
                        invocation: sample_invocation_info(sid, "t1", "c1"),
                        snapshot: Box::new(snap),
                    }
                };
                return (StatusCode::OK, serde_json::to_string(&reply).unwrap());
            }
            if method == "POST" && uri == "/api/v1/sessions/s1/recovery" {
                let req: RecoveryRequest = serde_json::from_slice(body).unwrap();
                st.last_recovery = Some(req.action);
                return (
                    StatusCode::OK,
                    serde_json::to_string(&sample_snapshot("s1", SessionPhase::Ready)).unwrap(),
                );
            }
            if method == "POST" && uri.starts_with("/api/v1/reload") {
                return (
                    StatusCode::OK,
                    serde_json::to_string(&ReloadReply {
                        disposition: WireReloadDisposition::Completed,
                        server: None,
                        warning: None,
                    })
                    .unwrap(),
                );
            }
            if method == "GET" && uri == "/api/v1/schedules" {
                return (
                    StatusCode::OK,
                    serde_json::to_string(&mf_protocol::schedules::ScheduleListReply {
                        server_time_ms: 1_000,
                        schedules: vec![mf_protocol::schedules::ScheduleInfo {
                            id: "sched-1".into(),
                            name: Some("Daily".into()),
                            flow: "assistant".into(),
                            expr: "@daily 09:00".into(),
                            timezone: None,
                            enabled: true,
                            state: mf_protocol::schedules::ScheduleState::Active,
                            target: mf_protocol::schedules::ScheduleTarget::Chat {
                                prompt: "hi".into(),
                                session_id: None,
                                queue_if_busy: false,
                            },
                            created_at_ms: 100,
                            updated_at_ms: 100,
                            next_window_start_ms: None,
                            next_window_end_ms: None,
                            planned_fire_at_ms: None,
                            last_fire_at_ms: None,
                            last_run_id: None,
                            last_session_id: None,
                            last_turn_id: None,
                            last_status: None,
                            last_error: None,
                            run_count: 0,
                        }],
                    })
                    .unwrap(),
                );
            }
            if method == "PATCH" && uri == "/api/v1/schedules/sched-1" {
                let req: UpdateScheduleRequest = serde_json::from_slice(body).unwrap();
                let enabled = req.enabled.unwrap_or(true);
                return (
                    StatusCode::OK,
                    serde_json::to_string(&mf_protocol::schedules::ScheduleInfo {
                        id: "sched-1".into(),
                        name: Some("Daily".into()),
                        flow: "assistant".into(),
                        expr: "@daily 09:00".into(),
                        timezone: None,
                        enabled,
                        state: if enabled {
                            mf_protocol::schedules::ScheduleState::Active
                        } else {
                            mf_protocol::schedules::ScheduleState::Paused
                        },
                        target: mf_protocol::schedules::ScheduleTarget::Chat {
                            prompt: "hi".into(),
                            session_id: None,
                            queue_if_busy: false,
                        },
                        created_at_ms: 100,
                        updated_at_ms: 200,
                        next_window_start_ms: None,
                        next_window_end_ms: None,
                        planned_fire_at_ms: None,
                        last_fire_at_ms: None,
                        last_run_id: None,
                        last_session_id: None,
                        last_turn_id: None,
                        last_status: None,
                        last_error: None,
                        run_count: 0,
                    })
                    .unwrap(),
                );
            }
            if method == "DELETE" && uri == "/api/v1/schedules/sched-1" {
                return (
                    StatusCode::OK,
                    serde_json::to_string(&mf_protocol::schedules::DeleteScheduleReply {
                        id: "sched-1".into(),
                        removed: true,
                    })
                    .unwrap(),
                );
            }
            if method == "DELETE" && uri == "/api/v1/sessions/s1" {
                return (
                    StatusCode::OK,
                    serde_json::to_string(&mf_protocol::chat::DeleteSessionReply {
                        id: "s1".into(),
                        removed: true,
                        title: Some("First session".into()),
                    })
                    .unwrap(),
                );
            }
            if method == "DELETE" && uri == "/api/v1/sessions/s2" {
                return (
                    StatusCode::OK,
                    serde_json::to_string(&mf_protocol::chat::DeleteSessionReply {
                        id: "s2".into(),
                        removed: true,
                        title: None,
                    })
                    .unwrap(),
                );
            }
            err_json("unmatched")
        });

        let controller = RemoteChatController::connect(
            server.config(),
            &sample_server_info(true, true),
            AttachMode::LocalEmbedded,
            None,
        )
        .unwrap();

        let run_cmd = |cmd: ChatCommand| {
            controller
                .shared
                .runtime
                .block_on(handle_command(Arc::clone(&controller.shared), cmd));
        };

        // ListSessions success & error.
        run_cmd(ChatCommand::ListSessions { after: None });
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Sessions(page) if page.sessions.len() == 1
        ));
        // DeleteSession success (active with title, non-active without title) & error.
        *controller.shared.active_session.lock().unwrap() = Some("s1".into());
        run_cmd(ChatCommand::DeleteSession {
            session_id: "s1".into(),
        });
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::SessionDeleted { id, notice: Some(msg) }
                if id == "s1" && msg.contains("First session")
        ));
        assert!(controller.shared.active_session.lock().unwrap().is_none());
        run_cmd(ChatCommand::DeleteSession {
            session_id: "s2".into(),
        });
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::SessionDeleted { id, notice: Some(msg) }
                if id == "s2" && msg == "Deleted chat"
        ));
        state.lock().unwrap().fail_all = true;
        run_cmd(ChatCommand::DeleteSession {
            session_id: "s1".into(),
        });
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Error {
                admission: false,
                ..
            }
        ));
        run_cmd(ChatCommand::ListSessions { after: None });
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Error {
                admission: false,
                ..
            }
        ));

        // Load error when session_state fails, error when display_page fails, and success.
        run_cmd(ChatCommand::Load {
            session_id: "s1".into(),
            before: None,
        });
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Error {
                admission: false,
                source: ChatRunError::Remote { .. },
            }
        ));
        state.lock().unwrap().fail_all = false;
        state.lock().unwrap().fail_messages = true;
        run_cmd(ChatCommand::Load {
            session_id: "s1".into(),
            before: Some(2),
        });
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Error {
                admission: false,
                source: ChatRunError::Domain { .. },
            }
        ));
        state.lock().unwrap().fail_messages = false;

        // ListModels success & error.
        run_cmd(ChatCommand::ListModels);
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Models(Ok(models)) if models.len() == 1 && models[0].id == "gpt-test"
        ));
        state.lock().unwrap().fail_all = true;
        run_cmd(ChatCommand::ListModels);
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Models(Err(_))
        ));

        // ListSchedules, ToggleSchedule (pause & resume), and DeleteSchedule error & success.
        run_cmd(ChatCommand::ListSchedules);
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Schedules(Err(_))
        ));
        run_cmd(ChatCommand::ToggleSchedule {
            id: "sched-1".into(),
            enabled: false,
        });
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::ScheduleNotice(msg) if msg.contains("Schedule update failed")
        ));
        run_cmd(ChatCommand::DeleteSchedule {
            id: "sched-1".into(),
        });
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::ScheduleNotice(msg) if msg.contains("Delete failed")
        ));
        state.lock().unwrap().fail_all = false;
        run_cmd(ChatCommand::ListSchedules);
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Schedules(Ok(items)) if items.len() == 1 && items[0].id == "sched-1"
        ));
        run_cmd(ChatCommand::ToggleSchedule {
            id: "sched-1".into(),
            enabled: false,
        });
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::ScheduleUpserted { schedule, notice: Some(msg) }
                if !schedule.enabled && msg.contains("Paused")
        ));
        run_cmd(ChatCommand::ToggleSchedule {
            id: "sched-1".into(),
            enabled: true,
        });
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::ScheduleUpserted { schedule, notice: Some(msg) }
                if schedule.enabled && msg.contains("Resumed")
        ));
        run_cmd(ChatCommand::DeleteSchedule {
            id: "sched-1".into(),
        });
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::ScheduleDeleted { id, notice: Some(msg) }
                if id == "sched-1" && msg.contains("Deleted")
        ));
        state.lock().unwrap().fail_all = true;

        // SelectModel error & success.
        run_cmd(ChatCommand::SelectModel {
            model: "gpt-test".into(),
        });
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Error {
                admission: false,
                ..
            }
        ));
        state.lock().unwrap().fail_all = false;
        run_cmd(ChatCommand::SelectModel {
            model: "gpt-test".into(),
        });
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::ModelSelected {
                model: Some(ref m),
                context_window: Some(64_000),
                automatic: false,
                warning: Some(_),
            } if m == "gpt-test"
        ));

        // Submit: create_session failure, create_session + Started, Queued, and submit_turn error.
        state.lock().unwrap().fail_all = true;
        controller.shared.busy.store(true, Ordering::Release);
        run_cmd(ChatCommand::Submit {
            session_id: None,
            prompt: "hi".into(),
        });
        assert!(!controller.busy());
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Error {
                admission: true,
                ..
            }
        ));

        state.lock().unwrap().fail_all = false;
        run_cmd(ChatCommand::Submit {
            session_id: None,
            prompt: "hi".into(),
        });
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Submitted { ref session, .. } if session.id == "s-new"
        ));

        state.lock().unwrap().submit_queued = true;
        run_cmd(ChatCommand::Submit {
            session_id: Some("s1".into()),
            prompt: "later".into(),
        });
        assert_eq!(controller.shared.followups.lock().unwrap().len(), 1);
        state.lock().unwrap().submit_queued = false;

        state.lock().unwrap().fail_all = true;
        controller.shared.busy.store(true, Ordering::Release);
        run_cmd(ChatCommand::Submit {
            session_id: Some("s1".into()),
            prompt: "fail".into(),
        });
        assert!(!controller.busy());
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Error {
                admission: true,
                ..
            }
        ));

        // Retry with no active session clears busy and returns early.
        *controller.shared.active_session.lock().unwrap() = None;
        controller.shared.busy.store(true, Ordering::Release);
        run_cmd(ChatCommand::Retry {
            turn_id: "t1".into(),
        });
        assert!(!controller.busy());

        // Retry with active session: error, Queued, and Started.
        *controller.shared.active_session.lock().unwrap() = Some("s1".into());
        controller.shared.busy.store(true, Ordering::Release);
        run_cmd(ChatCommand::Retry {
            turn_id: "t1".into(),
        });
        assert!(!controller.busy());
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Error {
                admission: true,
                ..
            }
        ));

        state.lock().unwrap().fail_all = false;
        state.lock().unwrap().submit_queued = true;
        run_cmd(ChatCommand::Retry {
            turn_id: "t1".into(),
        });
        state.lock().unwrap().submit_queued = false;

        *controller.shared.active_invocation.lock().unwrap() = None;
        run_cmd(ChatCommand::Retry {
            turn_id: "t1".into(),
        });
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Submitted { ref prompt, .. } if prompt == "retried prompt"
        ));

        // Save / Abandon with no active session, then Save, Abandon, and error.
        *controller.shared.active_session.lock().unwrap() = None;
        run_cmd(ChatCommand::Save);
        *controller.shared.active_session.lock().unwrap() = Some("s1".into());
        run_cmd(ChatCommand::Save);
        assert_eq!(
            state.lock().unwrap().last_recovery,
            Some(RecoveryAction::Save)
        );
        run_cmd(ChatCommand::Abandon);
        assert_eq!(
            state.lock().unwrap().last_recovery,
            Some(RecoveryAction::Discard)
        );
        state.lock().unwrap().fail_all = true;
        run_cmd(ChatCommand::Abandon);
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Error {
                admission: false,
                ..
            }
        ));

        // Reload command error & success.
        run_cmd(ChatCommand::Reload);
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Error {
                admission: false,
                ..
            }
        ));
        state.lock().unwrap().fail_all = false;
        run_cmd(ChatCommand::Reload);

        controller.close().unwrap();
    }

    #[test]
    fn handle_ws_messages_and_snapshots_cover_all_events_and_observations() {
        let server = MockHttpServer::start(|method, uri, _| {
            if method == "GET" && uri.starts_with("/api/v1/sessions/s1/messages") {
                return (
                    StatusCode::OK,
                    serde_json::to_string(&sample_display_page_reply()).unwrap(),
                );
            }
            err_json("not found")
        });

        let controller = RemoteChatController::connect(
            server.config(),
            &sample_server_info(false, false),
            AttachMode::RemoteAttach,
            None,
        )
        .unwrap();

        let shared = &controller.shared;

        // GlobalEvent::ModelSelected, ContextWindowUpdated, and WorkflowReloaded.
        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::ModelSelected {
                    flow: None,
                    model: Some("gpt-next".into()),
                    context_window: Some(32_000),
                    automatic: true,
                    warning: None,
                },
            },
        );
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::ModelSelected {
                model: Some(ref m),
                automatic: true,
                ..
            } if m == "gpt-next"
        ));

        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::ContextWindowUpdated {
                    flow: None,
                    model: "gpt-next".into(),
                    context_window: Some(64_000),
                },
            },
        );
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::ContextWindow {
                ref model,
                context_window: Some(64_000),
            } if model == "gpt-next"
        ));

        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::WorkflowReloaded {
                    flow: None,
                    server: Box::new(sample_server_info(true, true)),
                    warning: Some("reloaded warning".into()),
                },
            },
        );
        assert!(controller.supports_steering());
        assert!(controller.supports_model_selection());
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Reloaded {
                supports_steering: true,
                supports_model_selection: true,
                warning: Some(_),
                ..
            }
        ));

        // Multi-flow registry global events are ignored gracefully by single-flow chat controller.
        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::FlowUnregistered {
                    name: "other".into(),
                },
            },
        );

        // SessionSnapshot: running + preview + compacting + retained + returned (matching + foreign client).
        let mut snap = sample_snapshot("s1", SessionPhase::Running);
        let inv_dto = sample_invocation_info("s1", "t-snap", "c-snap");
        snap.active_invocation = Some(inv_dto.clone());
        snap.active_prompt = Some("running prompt".into());
        snap.compacting = true;
        snap.preview = LivePreviewSnapshot {
            invocation: Some(inv_dto.clone()),
            segments: vec![PreviewSegmentDto {
                model_call_id: "mc-1".into(),
                tool: None,
                text: "streamed".into(),
            }],
            subagents: vec![sample_live_subagent_dto()],
            warning: None,
            incomplete: false,
            revision: 1,
        };
        snap.returned = vec![
            ReturnedInput {
                id: 1,
                text: "for-other-client".into(),
                kind: ReturnedInputKind::NextTurn,
                invocation: None,
                target_client_id: Some("other-client".into()),
            },
            ReturnedInput {
                id: 2,
                text: "returned-steering".into(),
                kind: ReturnedInputKind::Steering,
                invocation: Some(inv_dto.clone()),
                target_client_id: None,
            },
            ReturnedInput {
                id: 3,
                text: "returned-next".into(),
                kind: ReturnedInputKind::NextTurn,
                invocation: None,
                target_client_id: Some(shared.client_id.clone()),
            },
        ];
        handle_ws_message(
            shared,
            WsServerMessage::SessionSnapshot {
                snapshot: Box::new(snap),
            },
        );
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Submitted { .. }
        ));
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Preview { .. }
        ));
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Compacting { active: true, .. }
        ));
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::UnsentSteering { ref prompts, .. } if prompts.as_slice() == ["returned-steering"]
        ));
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::UnsentNextTurns { ref prompts, .. } if prompts.as_slice() == ["returned-next"]
        ));

        // SessionSnapshot with changed pending_confirmations emits ChatEvent::ToolConfirmations.
        let mut confirm_snap = sample_snapshot("s1", SessionPhase::Running);
        confirm_snap.pending_confirmations = vec![ToolConfirmationDto {
            id: "confirm-snap".into(),
            invocation: inv_dto.clone(),
            tool_call_id: "call_snap".into(),
            tool_name: "bash".into(),
            arguments: serde_json::json!({"command": "git status"}),
            decision: "ask_user".into(),
            risk_level: "medium".into(),
            user_authorization: "implied".into(),
            rationale: "Snapshot confirmation".into(),
        }];
        handle_ws_message(
            shared,
            WsServerMessage::SessionSnapshot {
                snapshot: Box::new(confirm_snap),
            },
        );
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::ToolConfirmations(ref items) if items.len() == 1 && items[0].id == "confirm-snap"
        ));

        // SessionEvent ignored when active_session doesn't match.
        handle_ws_message(
            shared,
            WsServerMessage::SessionEvent {
                envelope: Box::new(SessionEventEnvelope {
                    session_id: "s1".into(),
                    seq: 2,
                    revision: 2,
                    event: SessionEvent::CompactingChanged {
                        invocation: inv_dto.clone(),
                        active: false,
                    },
                }),
            },
        );

        // Now activate s1 and exercise SessionEvent variants.
        *shared.active_session.lock().unwrap() = Some("s1".into());
        handle_ws_message(
            shared,
            WsServerMessage::SessionEvent {
                envelope: Box::new(SessionEventEnvelope {
                    session_id: "s1".into(),
                    seq: 20,
                    revision: 20,
                    event: SessionEvent::ToolConfirmationsUpdated {
                        confirmations: vec![ToolConfirmationDto {
                            id: "confirm-ws".into(),
                            invocation: inv_dto.clone(),
                            tool_call_id: "call_1".into(),
                            tool_name: "bash".into(),
                            arguments: serde_json::json!({"command": "echo hi"}),
                            decision: "ask_user".into(),
                            risk_level: "medium".into(),
                            user_authorization: "implied".into(),
                            rationale: "Check command.".into(),
                        }],
                    },
                }),
            },
        );
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::ToolConfirmations(ref items) if items.len() == 1 && items[0].id == "confirm-ws"
        ));
        handle_ws_message(
            shared,
            WsServerMessage::SessionEvent {
                envelope: Box::new(SessionEventEnvelope {
                    session_id: "s1".into(),
                    seq: 3,
                    revision: 2,
                    event: SessionEvent::CompactingChanged {
                        invocation: inv_dto.clone(),
                        active: false,
                    },
                }),
            },
        );
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Compacting { active: false, .. }
        ));

        handle_ws_message(
            shared,
            WsServerMessage::SessionEvent {
                envelope: Box::new(SessionEventEnvelope {
                    session_id: "s1".into(),
                    seq: 4,
                    revision: 2,
                    event: SessionEvent::ToolExecutionUpdated {
                        invocation: inv_dto.clone(),
                        execution: ToolExecutionDto {
                            id: "tc-1".into(),
                            name: "bash".into(),
                            phase: ToolExecutionPhaseDto::Running,
                            elapsed_ms: 10,
                        },
                    },
                }),
            },
        );

        // TurnFinished with result parsed from retained.result.
        let conv_result =
            serde_json::to_value(mf_chat::ConversationResult::assistant("kept")).unwrap();
        handle_ws_message(
            shared,
            WsServerMessage::SessionEvent {
                envelope: Box::new(SessionEventEnvelope {
                    session_id: "s1".into(),
                    seq: 5,
                    revision: 3,
                    event: SessionEvent::TurnFinished {
                        invocation: inv_dto.clone(),
                        phase: SessionPhase::Unsaved,
                        detail: Some("unsaved".into()),
                        notice: None,
                        diagnostics: vec!["diag".into()],
                        result: None,
                        saved: false,
                        elapsed_ms: Some(15),
                        history_version: 2,
                        next_sequence: 4,
                        context_tokens: Some(420),
                        session: Box::new(sample_session_info("s1", 4)),
                        retained: Some(Box::new(RetainedSummary {
                            invocation: inv_dto,
                            status: "succeeded".into(),
                            messages: Vec::new(),
                            usages: Vec::new(),
                            footer: None,
                            compaction: None,
                            error: None,
                            can_save: true,
                            result: Some(conv_result),
                            diagnostics: Vec::new(),
                        })),
                        stderr: String::new(),
                        capture_error: None,
                        exit_code: Some(0),
                        signal: None,
                    },
                }),
            },
        );
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::RemoteFinished {
                retained: true,
                result: Some(_),
                ..
            }
        ));

        // SessionUpdated triggers display page reload.
        handle_ws_message(
            shared,
            WsServerMessage::SessionEvent {
                envelope: Box::new(SessionEventEnvelope {
                    session_id: "s1".into(),
                    seq: 6,
                    revision: 4,
                    event: SessionEvent::SessionUpdated {
                        session: sample_session_info("s1", 4),
                    },
                }),
            },
        );
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Loaded {
                ref session,
                context_tokens: Some(420),
                ..
            } if session.id == "s1"
        ));

        // ObservationStarted ignored for wrong session, accepted for active session.
        let run_info = ObservationRunInfo {
            run_id: RunId::new().to_string(),
            workflow_id: "wf-demo".into(),
            started_at_ms: 100,
            finished_at_ms: None,
            exit_code: None,
            signal: None,
            elapsed_ms: 25,
            truncated: false,
            last_obs_seq: 0,
        };
        handle_ws_message(
            shared,
            WsServerMessage::ObservationStarted {
                target: ObservationTarget::Session {
                    session_id: "other".into(),
                },
                run: run_info.clone(),
                description: None,
            },
        );
        assert!(shared.observation.lock().unwrap().is_none());

        handle_ws_message(
            shared,
            WsServerMessage::ObservationStarted {
                target: ObservationTarget::Session {
                    session_id: "s1".into(),
                },
                run: run_info.clone(),
                description: None,
            },
        );
        let obs = match next_non_connection_event(&controller) {
            ChatEvent::Observing(obs) => obs,
            other => panic!(
                "expected Observing, got {:?}",
                std::mem::discriminant(&other)
            ),
        };

        handle_ws_message(
            shared,
            WsServerMessage::ObservationOutput {
                target: ObservationTarget::Session {
                    session_id: "s1".into(),
                },
                run_id: run_info.run_id.clone(),
                stream: ObservationStream::Stderr,
                text: "stderr line\n".into(),
            },
        );
        assert!(obs.capture_view().stderr_tail.contains("stderr line"));

        handle_ws_message(
            shared,
            WsServerMessage::ObservationFinished {
                target: ObservationTarget::Session {
                    session_id: "s1".into(),
                },
                run_id: run_info.run_id,
                exit_code: Some(0),
                signal: None,
                elapsed_ms: 50,
                capture_error: Some("truncated output".into()),
            },
        );
        assert!(obs.status().is_some());
        assert_eq!(
            obs.capture_view().error.as_deref(),
            Some("truncated output")
        );

        // WsServerMessage::Error emits ChatEvent::Error.
        handle_ws_message(
            shared,
            WsServerMessage::Error(ErrorReply {
                code: ErrorCode::Internal,
                message: "ws failure".into(),
            }),
        );
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Error {
                admission: false,
                source: ChatRunError::Remote { ref message },
            } if message == "ws failure"
        ));

        // Unhandled message variant (Pong) is ignored cleanly.
        handle_ws_message(shared, WsServerMessage::Pong { nonce: 42 });

        controller.close().unwrap();
    }

    #[test]
    fn flow_scoped_chat_controller_filters_global_events_and_reports_flow_badge() {
        let server_info = sample_server_info(true, true);
        let controller = RemoteChatController::connect_with_flow(
            RemoteConfig {
                endpoint: RemoteEndpoint::parse("http://127.0.0.1:1").unwrap(),
                token: None,
                observe: false,
            },
            &server_info,
            AttachMode::RemoteAttach,
            None,
            Some("assistant".into()),
        )
        .unwrap();
        assert_eq!(controller.flow_name(), Some("assistant"));

        let shared = &controller.shared;
        // Foreign flow global events are ignored.
        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::ModelSelected {
                    flow: Some("other-chat".into()),
                    model: Some("wrong-model".into()),
                    context_window: Some(1_000),
                    automatic: false,
                    warning: None,
                },
            },
        );
        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::ContextWindowUpdated {
                    flow: Some("other-chat".into()),
                    model: "wrong-model".into(),
                    context_window: Some(2_000),
                },
            },
        );
        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::FlowUnregistered {
                    name: "other-chat".into(),
                },
            },
        );
        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::WorkflowReloaded {
                    flow: Some("other-chat".into()),
                    server: Box::new(server_info.clone()),
                    warning: None,
                },
            },
        );
        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::FlowReloaded {
                    flow: Box::new(mf_protocol::flows::FlowInfo {
                        name: "other-chat".into(),
                        kind: mf_protocol::flows::FlowKind::Chat,
                        executable: "/tmp/other".into(),
                        definition: None,
                        workflow_id: server_info.workflow_id.clone(),
                        description: server_info.description.clone(),
                        workflow: None,
                        chat: server_info.chat.clone(),
                        registered_at_ms: 1,
                    }),
                    warning: None,
                },
            },
        );
        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::FlowRegistered {
                    flow: Box::new(mf_protocol::flows::FlowInfo {
                        name: "new-flow".into(),
                        kind: mf_protocol::flows::FlowKind::Chat,
                        executable: "/tmp/new".into(),
                        definition: None,
                        workflow_id: server_info.workflow_id.clone(),
                        description: server_info.description.clone(),
                        workflow: None,
                        chat: server_info.chat.clone(),
                        registered_at_ms: 1,
                    }),
                },
            },
        );
        let mk_sched = |id: &str, flow: &str| mf_protocol::schedules::ScheduleInfo {
            id: id.into(),
            name: None,
            flow: flow.into(),
            expr: "@hourly".into(),
            timezone: None,
            enabled: true,
            state: mf_protocol::schedules::ScheduleState::Active,
            target: mf_protocol::schedules::ScheduleTarget::Chat {
                prompt: "ping".into(),
                session_id: None,
                queue_if_busy: false,
            },
            created_at_ms: 1,
            updated_at_ms: 1,
            next_window_start_ms: None,
            next_window_end_ms: None,
            planned_fire_at_ms: None,
            last_fire_at_ms: None,
            last_run_id: None,
            last_session_id: None,
            last_turn_id: None,
            last_status: None,
            last_error: None,
            run_count: 0,
        };
        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::ScheduleCreated {
                    schedule: Box::new(mk_sched("sched-other", "other-chat")),
                },
            },
        );
        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::ScheduleDeleted {
                    id: "sched-other".into(),
                    flow: "other-chat".into(),
                },
            },
        );
        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::ScheduleCreated {
                    schedule: Box::new(mk_sched("sched-own", "assistant")),
                },
            },
        );
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::ScheduleUpserted { schedule, notice: None } if schedule.id == "sched-own"
        ));
        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::ScheduleUpdated {
                    schedule: Box::new(mk_sched("sched-own", "assistant")),
                },
            },
        );
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::ScheduleUpserted { schedule, notice: None } if schedule.id == "sched-own"
        ));
        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::ScheduleDeleted {
                    id: "sched-own".into(),
                    flow: "assistant".into(),
                },
            },
        );
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::ScheduleDeleted { id, notice: None } if id == "sched-own"
        ));

        // SessionDeleted for another flow is ignored; own flow clears active session and emits event.
        *shared.active_session.lock().unwrap() = Some("sess-own".into());
        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::SessionDeleted {
                    id: "sess-own".into(),
                    flow: Some("other-chat".into()),
                },
            },
        );
        assert_eq!(
            shared.active_session.lock().unwrap().as_deref(),
            Some("sess-own")
        );
        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::SessionDeleted {
                    id: "sess-own".into(),
                    flow: Some("assistant".into()),
                },
            },
        );
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::SessionDeleted { id, notice: None } if id == "sess-own"
        ));
        assert!(shared.active_session.lock().unwrap().is_none());

        // Also cover ChatController::connect_flow and remote_badge formatting.
        let wrapped = crate::chat::ChatController::connect_flow(
            RemoteConfig {
                endpoint: RemoteEndpoint::parse("http://127.0.0.1:1").unwrap(),
                token: None,
                observe: false,
            },
            &server_info,
            AttachMode::RemoteAttach,
            Some("sess-init".into()),
            "assistant".into(),
        )
        .unwrap();
        assert_eq!(wrapped.flow_name(), Some("assistant"));
        assert_eq!(wrapped.initial_session_id(), Some("sess-init"));
        let (badge, _) = wrapped.remote_badge().unwrap();
        assert!(badge.contains("flow:assistant"), "{badge}");
        wrapped.close().unwrap();

        // Matching flow events are forwarded.
        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::ModelSelected {
                    flow: Some("assistant".into()),
                    model: Some("right-model".into()),
                    context_window: Some(64_000),
                    automatic: false,
                    warning: None,
                },
            },
        );
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::ModelSelected {
                model: Some(ref m),
                ..
            } if m == "right-model"
        ));

        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::FlowReloaded {
                    flow: Box::new(mf_protocol::flows::FlowInfo {
                        name: "assistant".into(),
                        kind: mf_protocol::flows::FlowKind::Chat,
                        executable: "/tmp/assistant".into(),
                        definition: None,
                        workflow_id: server_info.workflow_id.clone(),
                        description: server_info.description.clone(),
                        workflow: None,
                        chat: server_info.chat.clone(),
                        registered_at_ms: 1,
                    }),
                    warning: Some("flow reloaded".into()),
                },
            },
        );
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Reloaded {
                ref workflow_name,
                warning: Some(ref w),
                ..
            } if workflow_name == "assistant" && w == "flow reloaded"
        ));

        handle_ws_message(
            shared,
            WsServerMessage::GlobalEvent {
                event: GlobalEvent::FlowUnregistered {
                    name: "assistant".into(),
                },
            },
        );
        assert!(matches!(
            next_non_connection_event(&controller),
            ChatEvent::Error {
                source: ChatRunError::Remote { ref message },
                ..
            } if message.contains("unregistered")
        ));

        controller.close().unwrap();
    }
}
