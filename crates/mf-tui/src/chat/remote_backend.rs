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
        QueueInputRequest, RecoveryAction, RecoveryRequest, RetryTurnRequest, ReturnedInput,
        ReturnedInputKind, SelectModelRequest, SessionEvent, SessionInfo, SessionSnapshot,
        SteerInputRequest, SubmitTurnReply, SubmitTurnRequest, TextPayload, UserPlacementDto,
        WithdrawRequest,
    },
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
        let http = HttpClient::new(config.endpoint.clone(), config.token.clone()).map_err(|e| {
            ChatRunError::Remote {
                message: e.to_string(),
            }
        })?;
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
                model,
                context_window,
                automatic,
                warning,
            } => {
                let _ = shared.events_tx.send(ChatEvent::ModelSelected {
                    model,
                    context_window,
                    automatic,
                    warning,
                });
            }
            GlobalEvent::ContextWindowUpdated {
                model,
                context_window,
            } => {
                let _ = shared.events_tx.send(ChatEvent::ContextWindow {
                    model,
                    context_window,
                });
            }
            GlobalEvent::WorkflowReloaded { server, warning } => {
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
                            workflow_name: server.workflow_name,
                            warning,
                        });
                    }
                }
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
    Ok((
        convert_display_page(shared, session_id, reply)?,
        context_tokens,
    ))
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

fn resolve_text_payload(
    shared: &RemoteShared,
    session_id: Option<&str>,
    message_id: Option<&str>,
    argument: Option<usize>,
    payload: TextPayload,
) -> Text {
    if payload.truncated
        && let (Some(sid), Some(mid)) = (session_id, message_id)
        && let Ok(full) = shared
            .runtime
            .block_on(shared.http.message_body(sid, mid, argument))
    {
        return store_client_text(shared, full.text);
    }
    store_client_text(shared, payload.text)
}

fn convert_display_page(
    shared: &RemoteShared,
    session_id: &str,
    reply: DisplayPageReply,
) -> Result<display::Page, ChatError> {
    let mut messages = Vec::with_capacity(reply.messages.len());
    for rec in reply.messages {
        messages.push(convert_display_record(shared, session_id, rec));
    }
    Ok(display::Page {
        range: reply.range_start..reply.range_end,
        messages,
    })
}

fn convert_display_record(
    shared: &RemoteShared,
    session_id: &str,
    rec: DisplayRecordDto,
) -> display::Record {
    let msg_id = rec.id.clone();
    let message = convert_display_message(shared, Some(session_id), Some(&msg_id), rec.message);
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

fn convert_display_message(
    shared: &RemoteShared,
    session_id: Option<&str>,
    message_id: Option<&str>,
    msg: DisplayMessageDto,
) -> display::Message {
    match msg {
        DisplayMessageDto::User { content, placement } => display::Message::User {
            content: resolve_text_payload(shared, session_id, message_id, None, content),
            placement: from_placement_dto(placement),
        },
        DisplayMessageDto::System { content } => display::Message::System(resolve_text_payload(
            shared, session_id, message_id, None, content,
        )),
        DisplayMessageDto::Assistant { content, tools } => display::Message::Assistant {
            content: resolve_text_payload(shared, session_id, message_id, None, content),
            tools: tools
                .into_iter()
                .enumerate()
                .map(|(index, tool)| display::Tool {
                    id: tool.id,
                    name: tool.name,
                    arguments: resolve_text_payload(
                        shared,
                        session_id,
                        message_id,
                        Some(index),
                        tool.arguments,
                    ),
                })
                .collect(),
        },
        DisplayMessageDto::ToolResult { id, content, bytes } => display::Message::ToolResult {
            id,
            content: resolve_text_payload(shared, session_id, message_id, None, content),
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
            message: convert_display_message(shared, None, None, m.message),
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
