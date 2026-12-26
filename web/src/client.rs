use crate::{
    history::{HISTORY_BLOCK, HistoryPage, Transcript},
    selection::TranscriptSelection,
};
use ely_gpui_component::forms::{InputEvent, TextInput};
use gloo_net::http::{Method, RequestBuilder};
use gloo_timers::future::TimeoutFuture;
use gpui::{
    AppContext, ClipboardItem, Context, Entity, FocusHandle, Focusable, FollowMode, ListAlignment,
    ListOffset, ListState, Subscription, Task, Window, px,
};
use mf_protocol::{
    ErrorReply, PROTOCOL_VERSION, ServerInfo, WsClientMessage, WsServerMessage, WsTicketReply,
    chat::{
        CreateSessionRequest, DisplayMessageDto, DisplayPageReply, PreviewSegmentDto,
        QueueInputReply, QueueInputRequest, RecoveryAction, RecoveryRequest, RetainedSummary,
        RetryTurnRequest, ReturnedInput, SessionEvent, SessionInfo, SessionListReply, SessionPhase,
        SessionSnapshot, SteerInputReply, SteerInputRequest, SubmitTurnReply, SubmitTurnRequest,
        TurnFooter, WithdrawReply, WithdrawRequest,
    },
};
use serde::{Serialize, de::DeserializeOwned};
use std::{collections::BTreeMap, ops::Range, rc::Rc};
use wasm_bindgen::{JsCast, closure::Closure};
use web_sys::{CloseEvent, ErrorEvent, MessageEvent, WebSocket};

/// How many positions above the viewport to keep filled while the reader scrolls up.
const LOOKAHEAD: usize = 16;
/// Height hint for records that have not been measured yet; positioning anchors on indices.
const HINT_HEIGHT: f32 = 108.;

#[derive(Clone, Copy, PartialEq)]
pub enum Picker {
    Commands,
    Sessions,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreviewBlock {
    Text {
        model_call_id: String,
        text: String,
    },
    ToolCall {
        model_call_id: String,
        index: u64,
        name: Option<String>,
        arguments: String,
    },
    ToolOutput {
        model_call_id: String,
        tool_call_id: String,
        name: Option<String>,
        output: String,
    },
}

#[derive(Clone, Debug)]
pub enum UiAction {
    New,
    Switch { id: String },
    Send { text: String },
    Queue { text: String },
    Steer { text: String },
    Withdraw { steering: bool },
    Cancel,
    Retry,
    Save,
    Discard,
}

#[derive(Clone, Debug)]
pub struct WorkbenchState {
    pub workflow: String,
    pub supports_steering: bool,
    pub revision: u64,
    pub session: Option<SessionInfo>,
    pub phase: SessionPhase,
    pub turn: Option<String>,
    pub submission: Option<String>,
    pub preview: Vec<PreviewBlock>,
    pub retained_footer: Option<TurnFooter>,
    pub detail: Option<String>,
    pub can_steer: bool,
    pub followups: Vec<String>,
    pub steering: Vec<String>,
    pub history_version: u64,
}

impl WorkbenchState {
    fn from_server(info: &ServerInfo) -> Self {
        Self {
            workflow: info.workflow_name.clone(),
            supports_steering: info.chat.as_ref().is_some_and(|c| c.supports_steering),
            revision: 0,
            session: None,
            phase: SessionPhase::Ready,
            turn: None,
            submission: None,
            preview: Vec::new(),
            retained_footer: None,
            detail: None,
            can_steer: false,
            followups: Vec::new(),
            steering: Vec::new(),
            history_version: 0,
        }
    }

    fn apply_snapshot(&mut self, snap: &SessionSnapshot) {
        let next_turn = snap
            .active_invocation
            .as_ref()
            .map(|i| i.turn_id.clone())
            .or_else(|| snap.retained.as_ref().map(|r| r.invocation.turn_id.clone()));
        let keep_live_preview = snap.phase.running()
            && self.phase.running()
            && self.turn.is_some()
            && self.turn == next_turn
            && snap.preview.segments.is_empty()
            && !self.preview.is_empty();
        self.revision = snap.revision;
        self.session = Some(snap.session.clone());
        self.phase = snap.phase;
        self.turn = next_turn;
        self.submission = if snap.phase.running() || snap.retained.is_some() {
            snap.active_prompt.clone()
        } else {
            None
        };
        if !keep_live_preview {
            self.preview = if let Some(retained) = &snap.retained {
                preview_from_retained(retained)
            } else if snap.phase.running() || snap.phase == SessionPhase::Cancelled {
                preview_from_segments(&snap.preview.segments)
            } else {
                Vec::new()
            };
        }
        self.retained_footer = snap.retained.as_ref().and_then(|r| r.footer.clone());
        self.detail.clone_from(&snap.detail);
        self.can_steer = snap.can_steer;
        self.followups = snap.followups.iter().map(|e| e.preview.clone()).collect();
        self.steering = snap.steering.iter().map(|e| e.preview.clone()).collect();
        self.history_version = snap.history_version;
    }

    fn apply_preview_delta(&mut self, delta: &serde_json::Value) {
        let Some(kind) = delta.get("kind").and_then(|v| v.as_str()) else {
            return;
        };
        let Some(inner) = delta.get("delta") else {
            return;
        };
        match kind {
            "Text" => {
                let Some(call_id) = inner.get("model_call_id").and_then(|v| v.as_str()) else {
                    return;
                };
                let Some(text) = inner.get("text").and_then(|v| v.as_str()) else {
                    return;
                };
                if let Some(PreviewBlock::Text {
                    text: existing,
                    model_call_id,
                }) = self.preview.last_mut()
                    && model_call_id == call_id
                {
                    existing.push_str(text);
                } else {
                    self.preview.push(PreviewBlock::Text {
                        model_call_id: call_id.to_owned(),
                        text: text.to_owned(),
                    });
                }
            }
            "ToolCall" => {
                let Some(call_id) = inner.get("model_call_id").and_then(|v| v.as_str()) else {
                    return;
                };
                let index = inner.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
                let name = inner
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                let args = inner
                    .get("arguments")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if let Some(PreviewBlock::ToolCall {
                    name: existing_name,
                    arguments,
                    ..
                }) = self.preview.iter_mut().rev().find(|b| {
                    matches!(b, PreviewBlock::ToolCall { model_call_id, index: idx, .. } if model_call_id == call_id && *idx == index)
                }) {
                    if existing_name.is_none() && name.is_some() {
                        *existing_name = name;
                    }
                    arguments.push_str(args);
                } else {
                    self.preview.push(PreviewBlock::ToolCall {
                        model_call_id: call_id.to_owned(),
                        index,
                        name,
                        arguments: args.to_owned(),
                    });
                }
            }
            "ToolOutput" => {
                let Some(ctx) = inner.get("context") else {
                    return;
                };
                let Some(call_id) = ctx.get("model_call_id").and_then(|v| v.as_str()) else {
                    return;
                };
                let Some(tool_id) = ctx.get("tool_call_id").and_then(|v| v.as_str()) else {
                    return;
                };
                let name = ctx.get("name").and_then(|v| v.as_str()).map(str::to_owned);
                let value = inner
                    .get("value")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if let Some(PreviewBlock::ToolOutput { output, .. }) =
                    self.preview.iter_mut().rev().find(|b| {
                        matches!(b, PreviewBlock::ToolOutput { model_call_id, tool_call_id, .. } if model_call_id == call_id && tool_call_id == tool_id)
                    })
                {
                    *output = value.to_owned();
                } else {
                    self.preview.push(PreviewBlock::ToolOutput {
                        model_call_id: call_id.to_owned(),
                        tool_call_id: tool_id.to_owned(),
                        name,
                        output: value.to_owned(),
                    });
                }
            }
            _ => {}
        }
    }
}

fn preview_from_segments(segments: &[PreviewSegmentDto]) -> Vec<PreviewBlock> {
    segments
        .iter()
        .map(|seg| match &seg.tool {
            None => PreviewBlock::Text {
                model_call_id: seg.model_call_id.clone(),
                text: seg.text.clone(),
            },
            Some(tool) if tool.output => PreviewBlock::ToolOutput {
                model_call_id: seg.model_call_id.clone(),
                tool_call_id: tool.id.clone().unwrap_or_default(),
                name: tool.name.clone(),
                output: seg.text.clone(),
            },
            Some(tool) => PreviewBlock::ToolCall {
                model_call_id: seg.model_call_id.clone(),
                index: tool.index,
                name: tool.name.clone(),
                arguments: seg.text.clone(),
            },
        })
        .collect()
}

fn preview_from_retained(retained: &RetainedSummary) -> Vec<PreviewBlock> {
    let mut blocks = Vec::new();
    for msg in &retained.messages {
        if let DisplayMessageDto::Assistant { content, tools } = msg {
            if !content.is_empty() {
                blocks.push(PreviewBlock::Text {
                    model_call_id: String::new(),
                    text: content.clone(),
                });
            }
            for (idx, tool) in tools.iter().enumerate() {
                blocks.push(PreviewBlock::ToolCall {
                    model_call_id: String::new(),
                    index: idx as u64,
                    name: Some(tool.name.clone()),
                    arguments: tool.arguments.clone(),
                });
            }
        }
    }
    blocks
}

struct WsConnection {
    socket: WebSocket,
    _onopen: Closure<dyn FnMut()>,
    _onmessage: Closure<dyn FnMut(MessageEvent)>,
    _onclose: Closure<dyn FnMut(CloseEvent)>,
    _onerror: Closure<dyn FnMut(ErrorEvent)>,
}

impl WsConnection {
    fn send_command(&self, msg: &WsClientMessage) {
        if self.socket.ready_state() == WebSocket::OPEN
            && let Ok(text) = serde_json::to_string(msg)
        {
            let _ = self.socket.send_with_str(&text);
        }
    }
}

impl Drop for WsConnection {
    fn drop(&mut self) {
        self.socket.set_onopen(None);
        self.socket.set_onmessage(None);
        self.socket.set_onclose(None);
        self.socket.set_onerror(None);
        let _ = self.socket.close();
    }
}

pub struct Workbench {
    pub field: Entity<TextInput>,
    pub scope: FocusHandle,
    pub root: FocusHandle,
    pub state: Option<Box<WorkbenchState>>,
    pub transcript: Rc<Transcript>,
    pub entries: Rc<Vec<crate::history::Entry>>,
    pub list: ListState,
    /// The reader scrolled away from the newest records.
    pub away: bool,
    /// Records that arrived while the reader was away.
    pub fresh: usize,
    pub error: Option<String>,
    pub busy: bool,
    pub picker: Option<Picker>,
    pub sessions: Vec<SessionInfo>,
    pub next: Option<String>,
    pub selection: TranscriptSelection,
    pub copy_notice: Option<String>,
    copy_notice_gen: u64,
    token: Option<String>,
    client_id: String,
    subscribed_session: Option<String>,
    last_event_seq: Option<u64>,
    ws: Option<WsConnection>,
    ws_backoff_ms: u32,
    ws_generation: u64,
    visit_generation: u64,
    restored: Option<u64>,
    drafts: std::collections::HashMap<Option<String>, String>,
    /// Dropping these tasks on switch also cancels their callbacks if we return to the same session.
    loading: BTreeMap<i64, Task<()>>,
    _changes: Subscription,
}

const SESSION_STORAGE_KEY: &str = "mf.chat.session";

fn read_saved_session() -> Option<String> {
    let storage = web_sys::window()?.session_storage().ok()??;
    storage
        .get_item(SESSION_STORAGE_KEY)
        .ok()
        .flatten()
        .filter(|id| !id.is_empty())
}

fn write_saved_session(session_id: Option<&str>) {
    if let Some(window) = web_sys::window()
        && let Ok(Some(storage)) = window.session_storage()
    {
        match session_id {
            Some(id) => {
                let _ = storage.set_item(SESSION_STORAGE_KEY, id);
            }
            None => {
                let _ = storage.remove_item(SESSION_STORAGE_KEY);
            }
        }
    }
}

fn read_bearer_token() -> Option<String> {
    let window = web_sys::window()?;
    let location = window.location();
    for raw in [
        location
            .hash()
            .ok()
            .map(|s| s.trim_start_matches('#').to_owned()),
        location
            .search()
            .ok()
            .map(|s| s.trim_start_matches('?').to_owned()),
    ]
    .into_iter()
    .flatten()
    {
        for pair in raw.split('&') {
            if let Some(value) = pair.strip_prefix("token=")
                && !value.is_empty()
            {
                return Some(value.to_owned());
            }
        }
    }
    None
}

fn ws_url(ticket: &str) -> Result<String, String> {
    let window = web_sys::window().ok_or_else(|| "browser window unavailable".to_owned())?;
    let location = window.location();
    let proto = location.protocol().unwrap_or_else(|_| "http:".into());
    let host = location
        .host()
        .map_err(|_| "browser host unavailable".to_owned())?;
    let scheme = if proto == "https:" { "wss" } else { "ws" };
    Ok(format!("{scheme}://{host}/api/v1/ws?ticket={ticket}"))
}

async fn api_request<Req: Serialize, Res: DeserializeOwned>(
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<&Req>,
) -> Result<Res, String> {
    let mut builder = RequestBuilder::new(path).method(method);
    if let Some(token) = token {
        builder = builder.header("Authorization", &format!("Bearer {token}"));
    }
    let request = match body {
        Some(payload) => builder
            .json(payload)
            .map_err(|e| format!("failed to encode request: {e}"))?,
        None => builder
            .build()
            .map_err(|e| format!("failed to build request: {e}"))?,
    };
    let response = request
        .send()
        .await
        .map_err(|e| format!("network error: {e}"))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|e| format!("failed to read response: {e}"))?;
    if !(200..300).contains(&status) {
        if let Ok(err) = serde_json::from_str::<ErrorReply>(&text) {
            return Err(err.message);
        }
        return Err(if text.trim().is_empty() {
            format!("HTTP {status}")
        } else {
            text
        });
    }
    serde_json::from_str(&text).map_err(|e| format!("invalid server response: {e}"))
}

/// Where the old top entry sits in the new list after earlier blocks filled its gap.
fn resolve(
    entries: &[crate::history::Entry],
    transcript: &Transcript,
    anchor: crate::history::Entry,
) -> Option<usize> {
    use crate::history::Entry;
    let paints = |sequence: &i64| {
        transcript
            .row(*sequence)
            .is_some_and(|row| transcript.renders(row))
    };
    match anchor {
        Entry::Gap(block) => entries.iter().position(|entry| match entry {
            Entry::Row(sequence) => *sequence >= block * HISTORY_BLOCK && paints(sequence),
            Entry::Gap(next) => *next > block,
            Entry::Live => false,
        }),
        anchor => entries
            .iter()
            .position(|entry| *entry == anchor)
            .or_else(|| {
                let Entry::Row(sequence) = anchor else {
                    return None;
                };
                entries
                    .iter()
                    .position(|entry| *entry == Entry::Gap(sequence.div_euclid(HISTORY_BLOCK)))
            }),
    }
}

impl Workbench {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let field = cx.new(|cx| {
            TextInput::new(window, cx)
                .multi_line(1, 8)
                .label("Message")
                .placeholder("Message this workflow...")
        });
        window.focus(&field.read(cx).focus_handle(cx), cx);
        let changes = cx.subscribe(&field, |_, _, _: &InputEvent, cx| cx.notify());
        let list = ListState::new(0, ListAlignment::Bottom, px(400.));
        list.set_follow_mode(FollowMode::Tail);
        let client_id = format!("web-{}", (js_sys::Math::random() * 1e12) as u64);
        let mut view = Self {
            field,
            scope: cx.focus_handle(),
            root: cx.focus_handle(),
            state: None,
            transcript: Rc::default(),
            entries: Rc::default(),
            list: list.clone(),
            away: false,
            fresh: 0,
            error: None,
            busy: false,
            picker: None,
            sessions: vec![],
            next: None,
            selection: TranscriptSelection::default(),
            copy_notice: None,
            copy_notice_gen: 0,
            token: read_bearer_token(),
            client_id,
            subscribed_session: None,
            last_event_seq: None,
            ws: None,
            ws_backoff_ms: 500,
            ws_generation: 0,
            visit_generation: 0,
            restored: None,
            drafts: std::collections::HashMap::new(),
            loading: BTreeMap::new(),
            _changes: changes,
        };
        let weak = cx.entity().downgrade();
        list.set_scroll_handler(move |event, window, cx| {
            let away = event.is_scrolled;
            let weak = weak.clone();
            window.defer(cx, move |_, cx| {
                let _ = weak.update(cx, |view, cx| view.observe(away, cx));
            });
        });
        view.bootstrap(cx);
        view
    }

    fn bootstrap(&mut self, cx: &mut Context<Self>) {
        let token = self.token.clone();
        cx.spawn(async move |this, cx| {
            let info: Result<ServerInfo, String> =
                api_request::<(), _>(Method::GET, "/api/v1/server", token.as_deref(), None).await;
            let _ = this.update(cx, |view, cx| {
                match info {
                    Ok(server) => {
                        view.error = None;
                        view.state = Some(Box::new(WorkbenchState::from_server(&server)));
                        if let Some(saved_id) = read_saved_session() {
                            view.visit_generation = view.visit_generation.wrapping_add(1);
                            view.set_ws_session(Some(saved_id.clone()));
                            view.refresh_session_state(saved_id, true, cx);
                        }
                        view.connect_ws(cx);
                    }
                    Err(error) => {
                        view.error = Some(error);
                        view.schedule_bootstrap_retry(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn schedule_bootstrap_retry(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            TimeoutFuture::new(1500).await;
            let _ = this.update(cx, |view, cx| {
                if view.state.is_none() {
                    view.bootstrap(cx);
                }
            });
        })
        .detach();
    }

    fn connect_ws(&mut self, cx: &mut Context<Self>) {
        self.ws_generation = self.ws_generation.wrapping_add(1);
        let generation = self.ws_generation;
        self.ws = None;
        let token = self.token.clone();
        cx.spawn(async move |this, cx| {
            let ticket_res: Result<WsTicketReply, String> =
                api_request::<(), _>(Method::POST, "/api/v1/ws-ticket", token.as_deref(), None)
                    .await;
            let _ = this.update(cx, |view, cx| {
                if view.ws_generation != generation {
                    return;
                }
                let ticket = match ticket_res {
                    Ok(reply) => reply.ticket,
                    Err(error) => {
                        view.error = Some(error);
                        view.schedule_ws_reconnect(generation, cx);
                        cx.notify();
                        return;
                    }
                };
                let url = match ws_url(&ticket) {
                    Ok(url) => url,
                    Err(error) => {
                        view.error = Some(error);
                        cx.notify();
                        return;
                    }
                };
                let socket = match WebSocket::new(&url) {
                    Ok(ws) => ws,
                    Err(_) => {
                        view.schedule_ws_reconnect(generation, cx);
                        return;
                    }
                };

                let weak_open = cx.entity().downgrade();
                let async_cx_open = cx.to_async();
                let onopen = Closure::wrap(Box::new(move || {
                    let mut acx = async_cx_open.clone();
                    let _ = weak_open.update(&mut acx, |view, cx| {
                        if view.ws_generation != generation {
                            return;
                        }
                        view.ws_backoff_ms = 500;
                        view.send_ws_hello_and_subscribe();
                        if let Some(sid) = view.session() {
                            view.refresh_session_state(sid, false, cx);
                        }
                        cx.notify();
                    });
                }) as Box<dyn FnMut()>);

                let weak_msg = cx.entity().downgrade();
                let async_cx_msg = cx.to_async();
                let onmessage = Closure::wrap(Box::new(move |event: MessageEvent| {
                    if let Some(text) = event.data().as_string()
                        && let Ok(msg) = serde_json::from_str::<WsServerMessage>(&text)
                    {
                        let mut acx = async_cx_msg.clone();
                        let _ = weak_msg.update(&mut acx, |view, cx| {
                            if view.ws_generation == generation {
                                view.handle_ws_message(msg, cx);
                            }
                        });
                    }
                }) as Box<dyn FnMut(MessageEvent)>);

                let weak_close = cx.entity().downgrade();
                let async_cx_close = cx.to_async();
                let onclose = Closure::wrap(Box::new(move |_event: CloseEvent| {
                    let mut acx = async_cx_close.clone();
                    let _ = weak_close.update(&mut acx, |view, cx| {
                        if view.ws_generation == generation {
                            view.ws = None;
                            view.schedule_ws_reconnect(generation, cx);
                        }
                    });
                }) as Box<dyn FnMut(CloseEvent)>);

                let weak_err = cx.entity().downgrade();
                let async_cx_err = cx.to_async();
                let onerror = Closure::wrap(Box::new(move |_event: ErrorEvent| {
                    let mut acx = async_cx_err.clone();
                    let _ = weak_err.update(&mut acx, |view, cx| {
                        if view.ws_generation == generation {
                            view.ws = None;
                            view.schedule_ws_reconnect(generation, cx);
                        }
                    });
                }) as Box<dyn FnMut(ErrorEvent)>);

                socket.set_onopen(Some(onopen.as_ref().unchecked_ref()));
                socket.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
                socket.set_onclose(Some(onclose.as_ref().unchecked_ref()));
                socket.set_onerror(Some(onerror.as_ref().unchecked_ref()));
                view.ws = Some(WsConnection {
                    socket,
                    _onopen: onopen,
                    _onmessage: onmessage,
                    _onclose: onclose,
                    _onerror: onerror,
                });
            });
        })
        .detach();
    }

    fn schedule_ws_reconnect(&mut self, generation: u64, cx: &mut Context<Self>) {
        let delay = self.ws_backoff_ms;
        self.ws_backoff_ms = (self.ws_backoff_ms * 2).min(5000);
        cx.spawn(async move |this, cx| {
            TimeoutFuture::new(delay).await;
            let _ = this.update(cx, |view, cx| {
                if view.ws_generation == generation && view.ws.is_none() {
                    view.connect_ws(cx);
                }
            });
        })
        .detach();
    }

    fn send_ws_hello_and_subscribe(&self) {
        let Some(ws) = &self.ws else {
            return;
        };
        ws.send_command(&WsClientMessage::Hello {
            client_id: self.client_id.clone(),
            protocol_version: PROTOCOL_VERSION,
        });
        if let Some(sid) = &self.subscribed_session {
            ws.send_command(&WsClientMessage::SubscribeSession {
                session_id: sid.clone(),
                after_seq: self.last_event_seq,
            });
        }
    }

    fn set_ws_session(&mut self, session_id: Option<String>) {
        if self.subscribed_session == session_id {
            return;
        }
        if let (Some(ws), Some(old)) = (&self.ws, self.subscribed_session.take()) {
            ws.send_command(&WsClientMessage::UnsubscribeSession { session_id: old });
        }
        self.last_event_seq = None;
        if let Some(sid) = session_id {
            if let Some(ws) = &self.ws {
                ws.send_command(&WsClientMessage::SubscribeSession {
                    session_id: sid.clone(),
                    after_seq: None,
                });
            }
            self.subscribed_session = Some(sid);
        }
    }

    fn handle_ws_message(&mut self, msg: WsServerMessage, cx: &mut Context<Self>) {
        match msg {
            WsServerMessage::SessionSnapshot { snapshot } => {
                if self.session().as_deref() != Some(snapshot.session.id.as_str()) {
                    return;
                }
                self.last_event_seq = Some(snapshot.event_seq);
                let next_seq = snapshot.session.next_sequence;
                let returned = snapshot.returned.clone();
                if let Some(state) = self.state.as_deref_mut() {
                    state.apply_snapshot(&snapshot);
                }
                self.handle_returned_inputs(&snapshot.session.id, returned, cx);
                self.refresh_live_tail(next_seq, cx);
                cx.notify();
            }
            WsServerMessage::SessionEvent { envelope } => {
                if self.session().as_deref() != Some(envelope.session_id.as_str()) {
                    return;
                }
                self.last_event_seq = Some(envelope.seq);
                if let Some(state) = self.state.as_deref_mut() {
                    state.revision = envelope.revision;
                }
                match envelope.event {
                    SessionEvent::Submitted {
                        session,
                        invocation,
                        prompt,
                        ..
                    } => {
                        if let Some(state) = self.state.as_deref_mut() {
                            let same_turn = state.phase == SessionPhase::Running
                                && state.turn.as_deref() == Some(invocation.turn_id.as_str());
                            state.session = Some(session);
                            state.phase = SessionPhase::Running;
                            state.turn = Some(invocation.turn_id);
                            state.submission = Some(prompt);
                            state.can_steer = state.supports_steering;
                            if !same_turn {
                                state.preview.clear();
                                state.retained_footer = None;
                                state.detail = None;
                            }
                        }
                        self.remeasure_live();
                        cx.notify();
                    }
                    SessionEvent::PreviewDelta { delta, .. } => {
                        if let Some(state) = self.state.as_deref_mut() {
                            state.apply_preview_delta(&delta);
                        }
                        self.remeasure_live();
                        cx.notify();
                    }
                    SessionEvent::QueueUpdated {
                        followups,
                        steering,
                    } => {
                        if let Some(state) = self.state.as_deref_mut() {
                            state.followups = followups.into_iter().map(|e| e.preview).collect();
                            state.steering = steering.into_iter().map(|e| e.preview).collect();
                        }
                        cx.notify();
                    }
                    SessionEvent::TurnFinished {
                        invocation,
                        phase,
                        detail,
                        history_version,
                        next_sequence,
                        session,
                        retained,
                        ..
                    } => {
                        if let Some(state) = self.state.as_deref_mut() {
                            state.session = Some(*session);
                            state.phase = phase;
                            state.turn = Some(invocation.turn_id);
                            state.detail = detail;
                            state.history_version = history_version;
                            state.can_steer = false;
                            if let Some(retained) = retained.as_deref() {
                                state.preview = preview_from_retained(retained);
                                state.retained_footer.clone_from(&retained.footer);
                            } else {
                                state.submission = None;
                                state.retained_footer = None;
                                if phase != SessionPhase::Cancelled {
                                    state.preview.clear();
                                }
                            }
                        }
                        self.refresh_live_tail(next_sequence, cx);
                        cx.notify();
                    }
                    SessionEvent::UnsentReturned { returned } => {
                        self.handle_returned_inputs(&envelope.session_id, vec![returned], cx);
                        cx.notify();
                    }
                    SessionEvent::SessionUpdated { session } => {
                        let next_seq = session.next_sequence;
                        if let Some(state) = self.state.as_deref_mut() {
                            state.session = Some(session);
                        }
                        self.refresh_live_tail(next_seq, cx);
                        cx.notify();
                    }
                    _ => {}
                }
            }
            WsServerMessage::GlobalEvent { event } => {
                if let mf_protocol::GlobalEvent::WorkflowReloaded { server, .. } = event
                    && let Some(state) = self.state.as_deref_mut()
                {
                    state.workflow = server.workflow_name;
                    cx.notify();
                }
            }
            WsServerMessage::Error(err) => {
                if err.code == mf_protocol::ErrorCode::Stale
                    && let Some(sid) = self.session()
                {
                    self.last_event_seq = None;
                    if let Some(ws) = &self.ws {
                        ws.send_command(&WsClientMessage::SubscribeSession {
                            session_id: sid.clone(),
                            after_seq: None,
                        });
                    }
                    self.refresh_session_state(sid, false, cx);
                } else {
                    self.error = Some(err.message);
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    fn handle_returned_inputs(
        &mut self,
        session_id: &str,
        items: Vec<ReturnedInput>,
        cx: &mut Context<Self>,
    ) {
        for r in items {
            if r.target_client_id
                .as_deref()
                .is_some_and(|id| id != self.client_id)
            {
                continue;
            }
            if self.restored != Some(r.id) {
                let draft = self.field.read(cx).text().to_owned();
                let joined = if draft.is_empty() {
                    r.text.clone()
                } else {
                    format!("{draft}\n\n{}", r.text)
                };
                self.field
                    .update(cx, |field, cx| field.set_text(joined, cx));
                self.restored = Some(r.id);
            }
            if let Some(ws) = &self.ws {
                ws.send_command(&WsClientMessage::AckReturned {
                    session_id: session_id.to_owned(),
                    returned_id: r.id,
                });
            }
        }
    }

    fn remeasure_live(&mut self) {
        let count = self.entries.len();
        if count > 0 {
            self.list.remeasure_items(count - 1..count);
        }
    }

    fn refresh_live_tail(&mut self, next_sequence: i64, cx: &mut Context<Self>) {
        if next_sequence <= 0 {
            self.update_history(None, false, cx);
            return;
        }
        let tail_block = (next_sequence - 1).div_euclid(HISTORY_BLOCK);
        self.load_block_forced(tail_block, cx);
    }

    fn refresh_session_state(
        &mut self,
        session_id: String,
        switched: bool,
        cx: &mut Context<Self>,
    ) {
        let token = self.token.clone();
        let visit = self.visit_generation;
        cx.spawn(async move |this, cx| {
            let path = format!("/api/v1/sessions/{session_id}/state");
            let snap: Result<SessionSnapshot, String> =
                api_request::<(), _>(Method::GET, &path, token.as_deref(), None).await;
            let _ = this.update(cx, |view, cx| {
                if view.visit_generation != visit {
                    return;
                }
                match snap {
                    Ok(snapshot) => {
                        let next_seq = snapshot.session.next_sequence;
                        let returned = snapshot.returned.clone();
                        write_saved_session(Some(&snapshot.session.id));
                        if let Some(state) = view.state.as_deref_mut() {
                            state.apply_snapshot(&snapshot);
                        }
                        if switched {
                            view.update_history(None, true, cx);
                        }
                        view.handle_returned_inputs(&snapshot.session.id, returned, cx);
                        view.refresh_live_tail(next_seq, cx);
                    }
                    Err(error) => {
                        if switched {
                            write_saved_session(None);
                            view.set_ws_session(None);
                        } else {
                            view.error = Some(error);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn phase(&self) -> SessionPhase {
        self.state.as_ref().map_or(SessionPhase::Ready, |s| s.phase)
    }

    pub fn reading_past(&self) -> bool {
        self.away
    }

    fn session(&self) -> Option<String> {
        self.state
            .as_ref()
            .and_then(|s| s.session.as_ref())
            .map(|s| s.id.clone())
    }

    /// Jump to the newest records and keep following them.
    pub fn follow(&mut self, cx: &mut Context<Self>) {
        self.away = false;
        self.fresh = 0;
        self.list.set_follow_mode(FollowMode::Tail);
        cx.notify();
    }

    fn observe(&mut self, away: bool, cx: &mut Context<Self>) {
        if self.away != away {
            self.away = away;
            if !away {
                self.fresh = 0;
            }
            cx.notify();
        }
        self.load_visible(cx);
    }

    /// The positions the reader can currently see, widened by a screen of lookahead.
    fn window(&self) -> Range<usize> {
        let count = self.entries.len();
        if self.away {
            let top = self
                .list
                .logical_scroll_top()
                .item_ix
                .min(count.saturating_sub(1));
            top..(top + LOOKAHEAD).min(count)
        } else {
            count.saturating_sub(LOOKAHEAD)..count
        }
    }

    /// Load one block on demand, for the placeholder a reader can press.
    pub fn load_now(&mut self, block: i64, cx: &mut Context<Self>) {
        if self.loading.contains_key(&block) {
            return;
        }
        self.load_block_forced(block, cx);
    }

    fn load_block_forced(&mut self, block: i64, cx: &mut Context<Self>) {
        let Some(session) = self.session() else {
            return;
        };
        let token = self.token.clone();
        let visit = self.visit_generation;
        let start = block * HISTORY_BLOCK;
        let end = start + HISTORY_BLOCK;
        let task = cx.spawn(async move |this, cx| {
            let path = format!("/api/v1/sessions/{session}/messages?start={start}&end={end}");
            let reply: Result<DisplayPageReply, String> =
                api_request::<(), _>(Method::GET, &path, token.as_deref(), None).await;
            let _ = this.update(cx, |view, cx| {
                if view.visit_generation != visit {
                    return;
                }
                view.loading.remove(&block);
                if view.session().as_deref() != Some(session.as_str()) {
                    return;
                }
                match reply {
                    Ok(page) => {
                        view.update_history(Some(HistoryPage::from_reply(block, page)), false, cx)
                    }
                    Err(error) => view.error = Some(error),
                }
                cx.notify();
            });
        });
        self.loading.insert(block, task);
    }

    fn load_visible(&mut self, cx: &mut Context<Self>) {
        let window = self.window();
        let mut gaps = self.entries[window]
            .iter()
            .filter_map(|entry| crate::history::gap_block(*entry));
        let block = if self.away {
            gaps.next()
        } else {
            gaps.next_back()
        };
        if let Some(block) = block {
            self.load_now(block, cx);
        }
    }

    pub fn copy_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(text) = self.selection.extract_text() else {
            return false;
        };
        let chars = text.chars().count();
        let unit = if chars == 1 { "char" } else { "chars" };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copy_notice = Some(format!("Copied selection ({chars} {unit})"));
        self.copy_notice_gen = self.copy_notice_gen.wrapping_add(1);
        let generation = self.copy_notice_gen;
        cx.spawn(async move |this, cx| {
            TimeoutFuture::new(3000).await;
            let _ = this.update(cx, |view, cx| {
                if view.copy_notice_gen == generation {
                    view.copy_notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
        true
    }

    fn update_history(
        &mut self,
        page: Option<HistoryPage>,
        switched: bool,
        cx: &mut Context<Self>,
    ) {
        if switched {
            self.loading.clear();
            self.transcript = Rc::default();
            self.selection.clear_session();
            self.copy_notice = None;
            self.error = None;
        }
        if let Some(page) = page {
            if !switched && self.away {
                let tail = self.transcript.tail();
                self.fresh += page.items.iter().filter(|row| row.sequence >= tail).count();
            }
            Rc::make_mut(&mut self.transcript).absorb(page);
        } else if !switched {
            self.remeasure_live();
            return;
        }
        let mut entries = self.transcript.entries();
        if self.state.as_ref().is_some_and(|s| s.session.is_some()) {
            entries.push(crate::history::Entry::Live);
        }
        if !switched && entries == *self.entries {
            self.remeasure_live();
        } else {
            let top = self.list.logical_scroll_top();
            self.list
                .reset_with_uniform_height(entries.len(), px(HINT_HEIGHT));
            if !switched
                && self.away
                && let Some(&anchor) = self.entries.get(top.item_ix)
                && let Some(at) = resolve(&entries, &self.transcript, anchor)
            {
                self.list.scroll_to(ListOffset {
                    item_ix: at,
                    offset_in_item: if matches!(anchor, crate::history::Entry::Gap(_)) {
                        px(0.)
                    } else {
                        top.offset_in_item
                    },
                });
            }
            self.entries = Rc::new(entries);
        }
        if !self.away {
            self.list.scroll_to_end();
        }
        self.load_visible(cx);
    }

    pub fn apply(&mut self, action: UiAction, cx: &mut Context<Self>) {
        if self.busy || self.state.is_none() {
            return;
        }
        let token = self.token.clone();
        let client_id = self.client_id.clone();
        let current_session = self.session();
        let revision = self.state.as_ref().map(|s| s.revision);

        match action {
            UiAction::New => {
                self.visit_generation = self.visit_generation.wrapping_add(1);
                write_saved_session(None);
                let previous = current_session;
                self.drafts
                    .insert(previous, self.field.read(cx).text().to_owned());
                let restored = self.drafts.remove(&None).unwrap_or_default();
                self.field
                    .update(cx, |field, cx| field.set_text(restored, cx));
                self.set_ws_session(None);
                if let Some(state) = self.state.as_deref_mut() {
                    state.session = None;
                    state.phase = SessionPhase::Ready;
                    state.turn = None;
                    state.submission = None;
                    state.preview.clear();
                    state.retained_footer = None;
                    state.detail = None;
                    state.can_steer = false;
                    state.followups.clear();
                    state.steering.clear();
                }
                self.follow(cx);
                self.update_history(None, true, cx);
                cx.notify();
            }
            UiAction::Switch { id } => {
                self.visit_generation = self.visit_generation.wrapping_add(1);
                write_saved_session(Some(&id));
                let previous = current_session;
                if previous.as_deref() != Some(id.as_str()) {
                    self.drafts
                        .insert(previous, self.field.read(cx).text().to_owned());
                    let restored = self.drafts.remove(&Some(id.clone())).unwrap_or_default();
                    self.field
                        .update(cx, |field, cx| field.set_text(restored, cx));
                }
                self.set_ws_session(Some(id.clone()));
                self.follow(cx);
                self.refresh_session_state(id, true, cx);
            }
            UiAction::Send { text } => {
                self.busy = true;
                self.error = None;
                let clear_text = text.clone();
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let sid = match current_session {
                        Some(id) => Ok(id),
                        None => {
                            let req = CreateSessionRequest {
                                title: None,
                                prompt_title: Some(text.clone()),
                                max_title_chars: Some(48),
                                system: None,
                            };
                            api_request::<_, SessionInfo>(
                                Method::POST,
                                "/api/v1/sessions",
                                token.as_deref(),
                                Some(&req),
                            )
                            .await
                            .map(|s| s.id)
                        }
                    };
                    let result = match sid {
                        Ok(id) => {
                            let req = SubmitTurnRequest {
                                prompt: text,
                                expected_revision: None,
                                queue_if_busy: false,
                                client_id: Some(client_id),
                            };
                            api_request::<_, SubmitTurnReply>(
                                Method::POST,
                                &format!("/api/v1/sessions/{id}/turns"),
                                token.as_deref(),
                                Some(&req),
                            )
                            .await
                            .map(|reply| (id, reply))
                        }
                        Err(e) => Err(e),
                    };
                    let _ = this.update(cx, |view, cx| {
                        view.busy = false;
                        match result {
                            Ok((id, reply)) => {
                                if view.field.read(cx).text() == clear_text {
                                    view.field.update(cx, |f, cx| f.set_text("", cx));
                                }
                                let switched = view.session().as_deref() != Some(id.as_str());
                                if switched {
                                    view.visit_generation = view.visit_generation.wrapping_add(1);
                                }
                                write_saved_session(Some(&id));
                                view.set_ws_session(Some(id));
                                let snap = match reply {
                                    SubmitTurnReply::Started { snapshot, .. }
                                    | SubmitTurnReply::Queued { snapshot, .. } => snapshot,
                                };
                                let next_seq = snap.session.next_sequence;
                                if let Some(state) = view.state.as_deref_mut() {
                                    state.apply_snapshot(&snap);
                                }
                                if switched {
                                    view.update_history(None, true, cx);
                                }
                                view.refresh_live_tail(next_seq, cx);
                            }
                            Err(error) => view.error = Some(error),
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            UiAction::Queue { text } => {
                let Some(sid) = current_session else { return };
                self.busy = true;
                self.error = None;
                let clear_text = text.clone();
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let req = QueueInputRequest {
                        text,
                        expected_revision: revision,
                        client_id: Some(client_id),
                    };
                    let res: Result<QueueInputReply, String> = api_request(
                        Method::POST,
                        &format!("/api/v1/sessions/{sid}/queue"),
                        token.as_deref(),
                        Some(&req),
                    )
                    .await;
                    let _ = this.update(cx, |view, cx| {
                        view.busy = false;
                        match res {
                            Ok(reply) => {
                                if view.field.read(cx).text() == clear_text {
                                    view.field.update(cx, |f, cx| f.set_text("", cx));
                                }
                                if let Some(state) = view.state.as_deref_mut() {
                                    state.apply_snapshot(&reply.snapshot);
                                }
                            }
                            Err(error) => view.error = Some(error),
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            UiAction::Steer { text } => {
                let Some(sid) = current_session else { return };
                self.busy = true;
                self.error = None;
                let clear_text = text.clone();
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let req = SteerInputRequest {
                        text,
                        expected_revision: revision,
                        client_id: Some(client_id),
                    };
                    let res: Result<SteerInputReply, String> = api_request(
                        Method::POST,
                        &format!("/api/v1/sessions/{sid}/steer"),
                        token.as_deref(),
                        Some(&req),
                    )
                    .await;
                    let _ = this.update(cx, |view, cx| {
                        view.busy = false;
                        match res {
                            Ok(reply) => {
                                if view.field.read(cx).text() == clear_text {
                                    view.field.update(cx, |f, cx| f.set_text("", cx));
                                }
                                if let Some(state) = view.state.as_deref_mut() {
                                    state.apply_snapshot(&reply.snapshot);
                                }
                            }
                            Err(error) => view.error = Some(error),
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            UiAction::Withdraw { steering } => {
                let Some(sid) = current_session else { return };
                self.busy = true;
                self.error = None;
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let endpoint = if steering {
                        format!("/api/v1/sessions/{sid}/steer")
                    } else {
                        format!("/api/v1/sessions/{sid}/queue")
                    };
                    let req = WithdrawRequest {
                        id: None,
                        client_id: Some(client_id),
                    };
                    let res: Result<WithdrawReply, String> =
                        api_request(Method::DELETE, &endpoint, token.as_deref(), Some(&req)).await;
                    let _ = this.update(cx, |view, cx| {
                        view.busy = false;
                        match res {
                            Ok(reply) => {
                                if let Some(text) = reply.text {
                                    let draft = view.field.read(cx).text().to_owned();
                                    let joined = if draft.is_empty() {
                                        text
                                    } else {
                                        format!("{draft}\n\n{text}")
                                    };
                                    view.field.update(cx, |f, cx| f.set_text(joined, cx));
                                }
                                if let Some(state) = view.state.as_deref_mut() {
                                    state.apply_snapshot(&reply.snapshot);
                                }
                            }
                            Err(error) => view.error = Some(error),
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            UiAction::Cancel => {
                let Some(sid) = current_session else { return };
                self.busy = true;
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let res: Result<SessionSnapshot, String> = api_request::<(), _>(
                        Method::POST,
                        &format!("/api/v1/sessions/{sid}/cancel"),
                        token.as_deref(),
                        None,
                    )
                    .await;
                    let _ = this.update(cx, |view, cx| {
                        view.busy = false;
                        match res {
                            Ok(snap) => {
                                if let Some(state) = view.state.as_deref_mut() {
                                    state.apply_snapshot(&snap);
                                }
                            }
                            Err(error) => view.error = Some(error),
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            UiAction::Retry => {
                let Some(sid) = current_session else { return };
                let turn_id = self.state.as_ref().and_then(|s| s.turn.clone());
                self.busy = true;
                self.error = None;
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let req = RetryTurnRequest {
                        turn_id,
                        expected_revision: revision,
                        client_id: Some(client_id),
                    };
                    let res: Result<SubmitTurnReply, String> = api_request(
                        Method::POST,
                        &format!("/api/v1/sessions/{sid}/retry"),
                        token.as_deref(),
                        Some(&req),
                    )
                    .await;
                    let _ = this.update(cx, |view, cx| {
                        view.busy = false;
                        match res {
                            Ok(SubmitTurnReply::Started { snapshot, .. })
                            | Ok(SubmitTurnReply::Queued { snapshot, .. }) => {
                                if let Some(state) = view.state.as_deref_mut() {
                                    state.apply_snapshot(&snapshot);
                                }
                            }
                            Err(error) => view.error = Some(error),
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            UiAction::Save | UiAction::Discard => {
                let Some(sid) = current_session else { return };
                let recovery_action = if matches!(action, UiAction::Save) {
                    RecoveryAction::Save
                } else {
                    RecoveryAction::Discard
                };
                self.busy = true;
                self.error = None;
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let req = RecoveryRequest {
                        action: recovery_action,
                        expected_revision: revision,
                    };
                    let res: Result<SessionSnapshot, String> = api_request(
                        Method::POST,
                        &format!("/api/v1/sessions/{sid}/recovery"),
                        token.as_deref(),
                        Some(&req),
                    )
                    .await;
                    let _ = this.update(cx, |view, cx| {
                        view.busy = false;
                        match res {
                            Ok(snap) => {
                                let next_seq = snap.session.next_sequence;
                                if let Some(state) = view.state.as_deref_mut() {
                                    state.apply_snapshot(&snap);
                                }
                                view.refresh_live_tail(next_seq, cx);
                            }
                            Err(error) => view.error = Some(error),
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    pub fn send(&mut self, steer: bool, cx: &mut Context<Self>) {
        let text = self.field.read(cx).text().to_owned();
        if text.trim().is_empty() {
            return;
        }
        let action = if steer {
            if !self.state.as_ref().is_some_and(|s| s.can_steer) {
                return;
            }
            UiAction::Steer { text }
        } else if self.phase() == SessionPhase::Running {
            UiAction::Queue { text }
        } else if matches!(self.phase(), SessionPhase::Unsaved | SessionPhase::Stopping) {
            return;
        } else {
            UiAction::Send { text }
        };
        self.follow(cx);
        self.apply(action, cx);
    }

    fn fetch_sessions(&mut self, after: Option<String>, cx: &mut Context<Self>) {
        let token = self.token.clone();
        cx.spawn(async move |this, cx| {
            let path = match after {
                Some(cursor) => format!("/api/v1/sessions?limit=50&after={cursor}"),
                None => "/api/v1/sessions?limit=50".to_owned(),
            };
            let res: Result<SessionListReply, String> =
                api_request::<(), _>(Method::GET, &path, token.as_deref(), None).await;
            let _ = this.update(cx, |view, cx| {
                match res {
                    Ok(reply) => {
                        view.sessions.extend(reply.sessions);
                        view.next = reply.next_after;
                    }
                    Err(error) => view.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn show_picker(&mut self, which: Picker, cx: &mut Context<Self>) {
        if self.busy
            || which == Picker::Sessions
                && (self.phase().running() || self.phase() == SessionPhase::Unsaved)
        {
            return;
        }
        self.picker = Some(which);
        if which == Picker::Sessions {
            self.sessions.clear();
            self.next = None;
            self.fetch_sessions(None, cx);
        }
        cx.notify();
    }

    pub fn command(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.picker = None;
        match key {
            "commands" => self.show_picker(Picker::Commands, cx),
            "sessions" => self.show_picker(Picker::Sessions, cx),
            "next-page" => {
                self.picker = Some(Picker::Sessions);
                let next = self.next.clone();
                self.fetch_sessions(next, cx);
            }
            "latest" => self.follow(cx),
            "new" => self.apply(UiAction::New, cx),
            "cancel" => self.apply(UiAction::Cancel, cx),
            "retry" => {
                self.follow(cx);
                self.apply(UiAction::Retry, cx);
            }
            "save" => self.apply(UiAction::Save, cx),
            "discard" => self.apply(UiAction::Discard, cx),
            "withdraw" => self.apply(UiAction::Withdraw { steering: false }, cx),
            "unsteer" => self.apply(UiAction::Withdraw { steering: true }, cx),
            "steer" => self.send(true, cx),
            _ => {
                if let Some(id) = key.strip_prefix("session:") {
                    self.apply(UiAction::Switch { id: id.to_owned() }, cx);
                }
            }
        }
        if self.picker.is_none() {
            self.focus_editor(window, cx);
        }
        cx.notify();
    }

    pub fn focus_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.field.read(cx).focus_handle(cx), cx);
        cx.notify();
    }
}
