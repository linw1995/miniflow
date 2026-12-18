//! HTTP + WebSocket remote client supporting TCP/HTTPS and Unix Domain Sockets.

use futures::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full};
use hyper::{
    Method, Request,
    body::Bytes,
    client::conn::http1,
    header::{AUTHORIZATION, CONTENT_TYPE, HOST},
};
use hyper_util::rt::TokioIo;
use mf_protocol::{
    BinaryObservationFrame, ErrorCode, ErrorReply, HealthReply, ObservationTarget,
    PROTOCOL_VERSION, ReloadReply, ServerInfo, WsClientMessage, WsServerMessage, WsTicketReply,
    chat::{
        AgentRunPageReply, CreateSessionRequest, DisplayPageReply, MessageBodyReply,
        ModelsListReply, QueueInputReply, QueueInputRequest, RecoveryRequest, RetryTurnRequest,
        SelectModelReply, SelectModelRequest, SessionInfo, SessionListReply, SessionSnapshot,
        SteerInputReply, SteerInputRequest, SubmitTurnReply, SubmitTurnRequest,
        UpdateSessionRequest, WithdrawReply, WithdrawRequest,
    },
    decode_observation_frame,
    workflow::{RunOutputReply, RunSummary, RunsListReply, StartRunReply, StartRunRequest},
};
use serde::{Serialize, de::DeserializeOwned};
use snafu::{ResultExt, Snafu, ensure};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::UnixStream, sync::mpsc as tokio_mpsc};
use tokio_tungstenite::tungstenite::{self, Message as WsMessage, client::IntoClientRequest};
use url::Url;

const MAX_HTTP_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const WS_RECONNECT_INITIAL: Duration = Duration::from_millis(100);
const WS_RECONNECT_MAX: Duration = Duration::from_secs(5);

#[derive(Debug, Snafu)]
#[snafu(visibility(pub))]
pub enum RemoteError {
    #[snafu(display("invalid remote endpoint `{input}`: {reason}"))]
    Endpoint { input: String, reason: String },
    #[snafu(display("HTTP request failed: {message}"))]
    Http { message: String },
    #[snafu(display("server returned error ({code:?}): {message}"))]
    Api { code: ErrorCode, message: String },
    #[snafu(display("could not decode server response: {source}"))]
    Json { source: serde_json::Error },
    #[snafu(display("protocol version mismatch: server uses v{server}, client expects v{client}"))]
    ProtocolMismatch { server: u32, client: u32 },
    #[snafu(display("could not initialize remote client runtime: {source}"))]
    Runtime { source: std::io::Error },
}

/// Target server address (`http://`, `https://`, or `unix://`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteEndpoint {
    Http(Url),
    Unix(PathBuf),
}

impl RemoteEndpoint {
    pub fn parse(raw: &str) -> Result<Self, RemoteError> {
        let trimmed = raw.trim();
        ensure!(
            !trimmed.is_empty(),
            EndpointSnafu {
                input: raw.to_owned(),
                reason: "endpoint must not be empty",
            }
        );
        if let Some(path) = trimmed.strip_prefix("unix://") {
            ensure!(
                !path.is_empty(),
                EndpointSnafu {
                    input: raw.to_owned(),
                    reason: "unix:// endpoint requires a socket path",
                }
            );
            return Ok(Self::Unix(PathBuf::from(path)));
        }
        let url = Url::parse(trimmed).map_err(|error| {
            EndpointSnafu {
                input: raw.to_owned(),
                reason: error.to_string(),
            }
            .build()
        })?;
        ensure!(
            matches!(url.scheme(), "http" | "https"),
            EndpointSnafu {
                input: raw.to_owned(),
                reason: "supported schemes are http://, https://, and unix://",
            }
        );
        Ok(Self::Http(url))
    }

    pub fn display_label(&self) -> String {
        match self {
            Self::Http(url) => {
                let host = url.host_str().unwrap_or("localhost");
                match url.port() {
                    Some(port) => format!("{host}:{port}"),
                    None => host.to_owned(),
                }
            }
            Self::Unix(path) => format!("unix:{}", path.display()),
        }
    }

    fn ws_url(&self) -> Result<String, RemoteError> {
        match self {
            Self::Http(url) => {
                let mut ws = url.clone();
                let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
                ws.set_scheme(scheme).map_err(|()| {
                    EndpointSnafu {
                        input: url.to_string(),
                        reason: "could not derive websocket URL",
                    }
                    .build()
                })?;
                ws.set_path("/api/v1/ws");
                ws.set_query(None);
                Ok(ws.into())
            }
            Self::Unix(_) => Ok("ws://localhost/api/v1/ws".into()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RemoteConfig {
    pub endpoint: RemoteEndpoint,
    pub token: Option<String>,
    pub observe: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Connected,
    Reconnecting { attempt: u32, detail: String },
    Disconnected { detail: String },
}

/// Live events delivered from the background WebSocket session to the synchronous TUI loop.
#[derive(Debug)]
pub enum RemoteEvent {
    Connection(ConnectionState),
    Message(Box<WsServerMessage>),
    ObservationFrame(BinaryObservationFrame),
}

#[derive(Clone)]
pub struct HttpClient {
    endpoint: RemoteEndpoint,
    token: Option<String>,
    reqwest: reqwest::Client,
}

impl HttpClient {
    pub fn new(endpoint: RemoteEndpoint, token: Option<String>) -> Result<Self, RemoteError> {
        let reqwest = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|error| {
                HttpSnafu {
                    message: error.to_string(),
                }
                .build()
            })?;
        Ok(Self {
            endpoint,
            token,
            reqwest,
        })
    }

    pub fn endpoint(&self) -> &RemoteEndpoint {
        &self.endpoint
    }

    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    async fn request_json<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        method: Method,
        path_and_query: &str,
        body: Option<&Req>,
    ) -> Result<Resp, RemoteError> {
        let payload = body
            .map(serde_json::to_vec)
            .transpose()
            .context(JsonSnafu)?;
        let (status, bytes) = match &self.endpoint {
            RemoteEndpoint::Http(base) => {
                let url = join_url(base, path_and_query)?;
                let mut builder = self.reqwest.request(
                    reqwest::Method::from_bytes(method.as_str().as_bytes()).expect("valid method"),
                    url,
                );
                if let Some(token) = &self.token {
                    builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
                }
                if let Some(payload) = payload {
                    builder = builder
                        .header(CONTENT_TYPE, "application/json")
                        .body(payload);
                }
                let response = builder.send().await.map_err(|error| {
                    HttpSnafu {
                        message: error.to_string(),
                    }
                    .build()
                })?;
                let status = response.status().as_u16();
                let bytes = response.bytes().await.map_err(|error| {
                    HttpSnafu {
                        message: error.to_string(),
                    }
                    .build()
                })?;
                (status, bytes.to_vec())
            }
            RemoteEndpoint::Unix(path) => {
                let stream = UnixStream::connect(path).await.map_err(|error| {
                    HttpSnafu {
                        message: format!(
                            "could not connect to unix socket {}: {error}",
                            path.display()
                        ),
                    }
                    .build()
                })?;
                let (mut sender, conn) =
                    http1::handshake(TokioIo::new(stream))
                        .await
                        .map_err(|error| {
                            HttpSnafu {
                                message: error.to_string(),
                            }
                            .build()
                        })?;
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                let mut req = Request::builder()
                    .method(method)
                    .uri(path_and_query)
                    .header(HOST, "localhost");
                if let Some(token) = &self.token {
                    req = req.header(AUTHORIZATION, format!("Bearer {token}"));
                }
                let body = if let Some(payload) = payload {
                    req = req.header(CONTENT_TYPE, "application/json");
                    Full::new(Bytes::from(payload))
                } else {
                    Full::new(Bytes::new())
                };
                let request = req.body(body).map_err(|error| {
                    HttpSnafu {
                        message: error.to_string(),
                    }
                    .build()
                })?;
                let response = sender.send_request(request).await.map_err(|error| {
                    HttpSnafu {
                        message: error.to_string(),
                    }
                    .build()
                })?;
                let status = response.status().as_u16();
                let collected = response.into_body().collect().await.map_err(|error| {
                    HttpSnafu {
                        message: error.to_string(),
                    }
                    .build()
                })?;
                let bytes = collected.to_bytes();
                ensure!(
                    bytes.len() <= MAX_HTTP_RESPONSE_BYTES,
                    HttpSnafu {
                        message: "server response exceeded size limit",
                    }
                );
                (status, bytes.to_vec())
            }
        };

        if !(200..300).contains(&status) {
            if let Ok(error) = serde_json::from_slice::<ErrorReply>(&bytes) {
                return Err(ApiSnafu {
                    code: error.code,
                    message: error.message,
                }
                .build());
            }
            let message = String::from_utf8_lossy(&bytes).trim().to_owned();
            return Err(HttpSnafu {
                message: if message.is_empty() {
                    format!("HTTP {status}")
                } else {
                    format!("HTTP {status}: {message}")
                },
            }
            .build());
        }
        serde_json::from_slice(&bytes).context(JsonSnafu)
    }

    pub async fn health(&self) -> Result<HealthReply, RemoteError> {
        self.request_json::<(), _>(Method::GET, "/api/v1/health", None)
            .await
    }

    pub async fn server_info(&self) -> Result<ServerInfo, RemoteError> {
        let info: ServerInfo = self
            .request_json::<(), _>(Method::GET, "/api/v1/server", None)
            .await?;
        ensure!(
            info.protocol_version == PROTOCOL_VERSION,
            ProtocolMismatchSnafu {
                server: info.protocol_version,
                client: PROTOCOL_VERSION,
            }
        );
        Ok(info)
    }

    pub async fn reload(&self) -> Result<ReloadReply, RemoteError> {
        self.reload_with_session(None).await
    }

    pub async fn reload_with_session(
        &self,
        session_id: Option<&str>,
    ) -> Result<ReloadReply, RemoteError> {
        let path = match session_id {
            Some(id) => format!("/api/v1/reload?session_id={}", encode_query_component(id)),
            None => "/api/v1/reload".to_owned(),
        };
        self.request_json::<(), _>(Method::POST, &path, None).await
    }

    pub async fn ws_ticket(&self) -> Result<WsTicketReply, RemoteError> {
        self.request_json::<(), _>(Method::POST, "/api/v1/ws-ticket", None)
            .await
    }

    // --- Workflow endpoints ---

    pub async fn list_runs(&self) -> Result<RunsListReply, RemoteError> {
        self.request_json::<(), _>(Method::GET, "/api/v1/runs", None)
            .await
    }

    pub async fn start_run(&self, request: &StartRunRequest) -> Result<StartRunReply, RemoteError> {
        self.request_json(Method::POST, "/api/v1/runs", Some(request))
            .await
    }

    pub async fn get_run(&self, run_id: &str) -> Result<RunSummary, RemoteError> {
        self.request_json::<(), _>(Method::GET, &format!("/api/v1/runs/{run_id}"), None)
            .await
    }

    pub async fn get_run_output(&self, run_id: &str) -> Result<RunOutputReply, RemoteError> {
        self.request_json::<(), _>(Method::GET, &format!("/api/v1/runs/{run_id}/output"), None)
            .await
    }

    pub async fn cancel_run(&self, run_id: &str) -> Result<RunSummary, RemoteError> {
        self.request_json::<(), _>(Method::POST, &format!("/api/v1/runs/{run_id}/cancel"), None)
            .await
    }

    // --- Chat endpoints ---

    pub async fn list_sessions(
        &self,
        archived: bool,
        limit: usize,
        after: Option<&str>,
    ) -> Result<SessionListReply, RemoteError> {
        let mut path = format!("/api/v1/sessions?archived={archived}&limit={limit}");
        if let Some(after) = after {
            path.push_str("&after=");
            path.push_str(&encode_query_component(after));
        }
        self.request_json::<(), _>(Method::GET, &path, None).await
    }

    pub async fn create_session(
        &self,
        request: &CreateSessionRequest,
    ) -> Result<SessionInfo, RemoteError> {
        self.request_json(Method::POST, "/api/v1/sessions", Some(request))
            .await
    }

    pub async fn update_session(
        &self,
        session_id: &str,
        request: &UpdateSessionRequest,
    ) -> Result<SessionInfo, RemoteError> {
        self.request_json(
            Method::PATCH,
            &format!("/api/v1/sessions/{session_id}"),
            Some(request),
        )
        .await
    }

    pub async fn session_state(&self, session_id: &str) -> Result<SessionSnapshot, RemoteError> {
        self.request_json::<(), _>(
            Method::GET,
            &format!("/api/v1/sessions/{session_id}/state"),
            None,
        )
        .await
    }

    pub async fn display_page(
        &self,
        session_id: &str,
        start: i64,
        end: i64,
    ) -> Result<DisplayPageReply, RemoteError> {
        self.request_json::<(), _>(
            Method::GET,
            &format!("/api/v1/sessions/{session_id}/messages?start={start}&end={end}"),
            None,
        )
        .await
    }

    pub async fn message_body(
        &self,
        session_id: &str,
        message_id: &str,
        argument: Option<usize>,
    ) -> Result<MessageBodyReply, RemoteError> {
        let mut path = format!("/api/v1/sessions/{session_id}/messages/{message_id}/body");
        if let Some(index) = argument {
            path.push_str(&format!("?argument={index}"));
        }
        self.request_json::<(), _>(Method::GET, &path, None).await
    }

    pub async fn agent_run_page(
        &self,
        run_id: &str,
        start: i64,
        end: i64,
    ) -> Result<AgentRunPageReply, RemoteError> {
        self.request_json::<(), _>(
            Method::GET,
            &format!("/api/v1/agent-runs/{run_id}?start={start}&end={end}"),
            None,
        )
        .await
    }

    pub async fn list_models(&self) -> Result<ModelsListReply, RemoteError> {
        self.request_json::<(), _>(Method::GET, "/api/v1/models", None)
            .await
    }

    pub async fn select_model(
        &self,
        request: &SelectModelRequest,
    ) -> Result<SelectModelReply, RemoteError> {
        self.request_json(Method::POST, "/api/v1/models/select", Some(request))
            .await
    }

    pub async fn submit_turn(
        &self,
        session_id: &str,
        request: &SubmitTurnRequest,
    ) -> Result<SubmitTurnReply, RemoteError> {
        self.request_json(
            Method::POST,
            &format!("/api/v1/sessions/{session_id}/turns"),
            Some(request),
        )
        .await
    }

    pub async fn queue_input(
        &self,
        session_id: &str,
        request: &QueueInputRequest,
    ) -> Result<QueueInputReply, RemoteError> {
        self.request_json(
            Method::POST,
            &format!("/api/v1/sessions/{session_id}/queue"),
            Some(request),
        )
        .await
    }

    pub async fn withdraw_queue(
        &self,
        session_id: &str,
        request: &WithdrawRequest,
    ) -> Result<WithdrawReply, RemoteError> {
        self.request_json(
            Method::DELETE,
            &format!("/api/v1/sessions/{session_id}/queue"),
            Some(request),
        )
        .await
    }

    pub async fn steer_input(
        &self,
        session_id: &str,
        request: &SteerInputRequest,
    ) -> Result<SteerInputReply, RemoteError> {
        self.request_json(
            Method::POST,
            &format!("/api/v1/sessions/{session_id}/steer"),
            Some(request),
        )
        .await
    }

    pub async fn withdraw_steer(
        &self,
        session_id: &str,
        request: &WithdrawRequest,
    ) -> Result<WithdrawReply, RemoteError> {
        self.request_json(
            Method::DELETE,
            &format!("/api/v1/sessions/{session_id}/steer"),
            Some(request),
        )
        .await
    }

    pub async fn cancel_session(&self, session_id: &str) -> Result<SessionSnapshot, RemoteError> {
        self.request_json::<(), _>(
            Method::POST,
            &format!("/api/v1/sessions/{session_id}/cancel"),
            None,
        )
        .await
    }

    pub async fn retry_turn(
        &self,
        session_id: &str,
        request: &RetryTurnRequest,
    ) -> Result<SubmitTurnReply, RemoteError> {
        self.request_json(
            Method::POST,
            &format!("/api/v1/sessions/{session_id}/retry"),
            Some(request),
        )
        .await
    }

    pub async fn recover_session(
        &self,
        session_id: &str,
        request: &RecoveryRequest,
    ) -> Result<SessionSnapshot, RemoteError> {
        self.request_json(
            Method::POST,
            &format!("/api/v1/sessions/{session_id}/recovery"),
            Some(request),
        )
        .await
    }
}

#[derive(Default)]
struct SubscriptionTracker {
    runs: bool,
    sessions: BTreeMap<String, Option<u64>>,
    observations: BTreeMap<ObservationTarget, Option<u64>>,
}

/// Persistent background WebSocket client with automatic reconnect and resubscription.
pub struct WsClientHandle {
    client_id: String,
    cmd_tx: tokio_mpsc::UnboundedSender<WsClientMessage>,
    events: Mutex<std::sync::mpsc::Receiver<RemoteEvent>>,
    subscriptions: Arc<Mutex<SubscriptionTracker>>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl WsClientHandle {
    pub fn spawn(
        runtime: &tokio::runtime::Handle,
        endpoint: RemoteEndpoint,
        token: Option<String>,
    ) -> Self {
        let client_id = uuid::Uuid::new_v4().to_string();
        let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel();
        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let subscriptions = Arc::new(Mutex::new(SubscriptionTracker::default()));

        let worker_id = client_id.clone();
        let worker_subs = Arc::clone(&subscriptions);
        runtime.spawn(async move {
            ws_loop(
                endpoint,
                token,
                worker_id,
                worker_subs,
                cmd_rx,
                event_tx,
                shutdown_rx,
            )
            .await;
        });

        Self {
            client_id,
            cmd_tx,
            events: Mutex::new(event_rx),
            subscriptions,
            shutdown: Some(shutdown_tx),
        }
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    pub fn subscribe_runs(&self) {
        self.subscriptions.lock().unwrap().runs = true;
        let _ = self.cmd_tx.send(WsClientMessage::SubscribeRuns);
    }

    pub fn subscribe_session(&self, session_id: String, after_seq: Option<u64>) {
        self.subscriptions
            .lock()
            .unwrap()
            .sessions
            .insert(session_id.clone(), after_seq);
        let _ = self.cmd_tx.send(WsClientMessage::SubscribeSession {
            session_id,
            after_seq,
        });
    }

    pub fn unsubscribe_session(&self, session_id: &str) {
        self.subscriptions
            .lock()
            .unwrap()
            .sessions
            .remove(session_id);
        let _ = self.cmd_tx.send(WsClientMessage::UnsubscribeSession {
            session_id: session_id.to_owned(),
        });
    }

    pub fn subscribe_observation(
        &self,
        target: ObservationTarget,
        enabled: bool,
        after_seq: Option<u64>,
    ) {
        {
            let mut subs = self.subscriptions.lock().unwrap();
            if enabled {
                subs.observations.insert(target.clone(), after_seq);
            } else {
                subs.observations.remove(&target);
            }
        }
        let _ = self.cmd_tx.send(WsClientMessage::SubscribeObservation {
            target,
            enabled,
            after_seq,
        });
    }

    pub fn ack_returned(&self, session_id: String, returned_id: u64) {
        let _ = self.cmd_tx.send(WsClientMessage::AckReturned {
            session_id,
            returned_id,
        });
    }

    pub fn try_recv(&self) -> Option<RemoteEvent> {
        self.events.lock().unwrap().try_recv().ok()
    }
}

impl Drop for WsClientHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

async fn ws_loop(
    endpoint: RemoteEndpoint,
    token: Option<String>,
    client_id: String,
    subscriptions: Arc<Mutex<SubscriptionTracker>>,
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<WsClientMessage>,
    event_tx: std::sync::mpsc::Sender<RemoteEvent>,
    mut shutdown: tokio::sync::oneshot::Receiver<()>,
) {
    let mut attempt: u32 = 0;
    let mut delay = WS_RECONNECT_INITIAL;

    loop {
        if attempt == 0 {
            let _ = event_tx.send(RemoteEvent::Connection(ConnectionState::Connecting));
        }

        let connect_result = tokio::select! {
            _ = &mut shutdown => return,
            res = connect_ws(&endpoint, token.as_deref()) => res,
        };

        let mut stream = match connect_result {
            Ok(stream) => {
                attempt = 0;
                delay = WS_RECONNECT_INITIAL;
                let _ = event_tx.send(RemoteEvent::Connection(ConnectionState::Connected));
                stream
            }
            Err(error) => {
                attempt = attempt.saturating_add(1);
                let _ = event_tx.send(RemoteEvent::Connection(ConnectionState::Reconnecting {
                    attempt,
                    detail: error,
                }));
                tokio::select! {
                    _ = &mut shutdown => return,
                    _ = tokio::time::sleep(delay) => {}
                }
                delay = (delay * 2).min(WS_RECONNECT_MAX);
                continue;
            }
        };

        // Send Hello + replay active subscriptions immediately on connect/reconnect.
        let initial = {
            let subs = subscriptions.lock().unwrap();
            let mut msgs = vec![WsClientMessage::Hello {
                client_id: client_id.clone(),
                protocol_version: PROTOCOL_VERSION,
            }];
            if subs.runs {
                msgs.push(WsClientMessage::SubscribeRuns);
            }
            for (session_id, after_seq) in &subs.sessions {
                msgs.push(WsClientMessage::SubscribeSession {
                    session_id: session_id.clone(),
                    after_seq: *after_seq,
                });
            }
            for (target, after_seq) in &subs.observations {
                msgs.push(WsClientMessage::SubscribeObservation {
                    target: target.clone(),
                    enabled: true,
                    after_seq: *after_seq,
                });
            }
            msgs
        };

        let mut failed = false;
        for msg in initial {
            if let Ok(text) = serde_json::to_string(&msg)
                && stream.send(WsMessage::Text(text.into())).await.is_err()
            {
                failed = true;
                break;
            }
        }
        if failed {
            continue;
        }

        let disconnect_reason: String = loop {
            tokio::select! {
                _ = &mut shutdown => {
                    let _ = stream.close(None).await;
                    return;
                }
                maybe_cmd = cmd_rx.recv() => {
                    let Some(cmd) = maybe_cmd else { return; };
                    if let Ok(text) = serde_json::to_string(&cmd)
                        && let Err(error) = stream.send(WsMessage::Text(text.into())).await
                    {
                        break error.to_string();
                    }
                }
                maybe_frame = stream.next() => {
                    match maybe_frame {
                        Some(Ok(WsMessage::Text(text))) => {
                            if let Ok(msg) = serde_json::from_str::<WsServerMessage>(&text) {
                                update_cursors(&subscriptions, &msg);
                                if event_tx.send(RemoteEvent::Message(Box::new(msg))).is_err() {
                                    return;
                                }
                            }
                        }
                        Some(Ok(WsMessage::Binary(bytes))) => {
                            if let Ok(frame) = decode_observation_frame(&bytes) {
                                {
                                    let mut subs = subscriptions.lock().unwrap();
                                    if let Some(cursor) = subs.observations.get_mut(&frame.target) {
                                        *cursor = Some(frame.obs_seq);
                                    }
                                }
                                if event_tx.send(RemoteEvent::ObservationFrame(frame)).is_err() {
                                    return;
                                }
                            }
                        }
                        Some(Ok(WsMessage::Ping(payload))) => {
                            let _ = stream.send(WsMessage::Pong(payload)).await;
                        }
                        Some(Ok(WsMessage::Close(_))) => break "connection closed by server".into(),
                        Some(Ok(WsMessage::Pong(_) | WsMessage::Frame(_))) => {}
                        Some(Err(error)) => break error.to_string(),
                        None => break "connection closed".into(),
                    }
                }
            }
        };

        attempt = attempt.saturating_add(1);
        let _ = event_tx.send(RemoteEvent::Connection(ConnectionState::Reconnecting {
            attempt,
            detail: disconnect_reason,
        }));
        tokio::select! {
            _ = &mut shutdown => return,
            _ = tokio::time::sleep(delay) => {}
        }
        delay = (delay * 2).min(WS_RECONNECT_MAX);
    }
}

fn update_cursors(subscriptions: &Arc<Mutex<SubscriptionTracker>>, msg: &WsServerMessage) {
    let mut subs = subscriptions.lock().unwrap();
    match msg {
        WsServerMessage::SessionSnapshot { snapshot } => {
            if let Some(cursor) = subs.sessions.get_mut(&snapshot.session.id) {
                *cursor = Some(snapshot.event_seq);
            }
        }
        WsServerMessage::SessionEvent { envelope } => {
            if let Some(cursor) = subs.sessions.get_mut(&envelope.session_id) {
                *cursor = Some(envelope.seq);
            }
        }
        WsServerMessage::ObservationStarted { target, run, .. } => {
            if let Some(cursor) = subs.observations.get_mut(target) {
                // Only advance if our tracked cursor was unset; replay frames will update it.
                if cursor.is_none() || run.last_obs_seq == 0 {
                    *cursor = Some(0);
                }
            }
        }
        _ => {}
    }
}

enum ClientWsStream {
    Tcp(
        Box<
            tokio_tungstenite::WebSocketStream<
                tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
            >,
        >,
    ),
    Unix(Box<tokio_tungstenite::WebSocketStream<UnixStream>>),
}

impl ClientWsStream {
    async fn send(&mut self, msg: WsMessage) -> Result<(), tungstenite::Error> {
        match self {
            Self::Tcp(stream) => stream.send(msg).await,
            Self::Unix(stream) => stream.send(msg).await,
        }
    }

    async fn next(&mut self) -> Option<Result<WsMessage, tungstenite::Error>> {
        match self {
            Self::Tcp(stream) => stream.next().await,
            Self::Unix(stream) => stream.next().await,
        }
    }

    async fn close(
        &mut self,
        frame: Option<tungstenite::protocol::CloseFrame>,
    ) -> Result<(), tungstenite::Error> {
        match self {
            Self::Tcp(stream) => (**stream).close(frame).await,
            Self::Unix(stream) => (**stream).close(frame).await,
        }
    }
}

async fn connect_ws(
    endpoint: &RemoteEndpoint,
    token: Option<&str>,
) -> Result<ClientWsStream, String> {
    let ws_url = endpoint.ws_url().map_err(|e| e.to_string())?;
    let mut request = ws_url.into_client_request().map_err(|e| e.to_string())?;
    if let Some(token) = token {
        let header = tungstenite::http::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|e| e.to_string())?;
        request.headers_mut().insert(AUTHORIZATION, header);
    }
    match endpoint {
        RemoteEndpoint::Http(_) => {
            let (stream, _) = tokio_tungstenite::connect_async(request)
                .await
                .map_err(|e| e.to_string())?;
            Ok(ClientWsStream::Tcp(Box::new(stream)))
        }
        RemoteEndpoint::Unix(path) => {
            let unix = UnixStream::connect(path)
                .await
                .map_err(|e| format!("unix socket {}: {e}", path.display()))?;
            let (stream, _) = tokio_tungstenite::client_async(request, unix)
                .await
                .map_err(|e| e.to_string())?;
            Ok(ClientWsStream::Unix(Box::new(stream)))
        }
    }
}

fn join_url(base: &Url, path_and_query: &str) -> Result<Url, RemoteError> {
    base.join(path_and_query).map_err(|error| {
        EndpointSnafu {
            input: format!("{base}{path_and_query}"),
            reason: error.to_string(),
        }
        .build()
    })
}

fn encode_query_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => {
                use std::fmt::Write;
                let _ = write!(&mut out, "%{byte:02X}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_https_and_unix_endpoints() {
        assert!(matches!(
            RemoteEndpoint::parse("http://127.0.0.1:8787").unwrap(),
            RemoteEndpoint::Http(_)
        ));
        assert!(matches!(
            RemoteEndpoint::parse("https://mf.example.com").unwrap(),
            RemoteEndpoint::Http(_)
        ));
        assert_eq!(
            RemoteEndpoint::parse("unix:///tmp/mf.sock").unwrap(),
            RemoteEndpoint::Unix(PathBuf::from("/tmp/mf.sock"))
        );
        assert!(RemoteEndpoint::parse("ftp://example.com").is_err());
        assert!(RemoteEndpoint::parse("unix://").is_err());
    }
}
