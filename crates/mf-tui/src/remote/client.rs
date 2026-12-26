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
    PROTOCOL_VERSION, ReloadReply, ServerInfo, ServerMode, WsClientMessage, WsServerMessage,
    WsTicketReply,
    chat::{
        AgentRunPageReply, CreateSessionRequest, DeleteSessionReply, DisplayPageReply,
        ModelsListReply, QueueInputReply, QueueInputRequest, RecoveryRequest,
        RespondToolConfirmationReply, RespondToolConfirmationRequest, RetryTurnRequest,
        SelectModelReply, SelectModelRequest, SessionInfo, SessionListReply, SessionSnapshot,
        SteerInputReply, SteerInputRequest, SubmitTurnReply, SubmitTurnRequest,
        UpdateSessionRequest, WithdrawReply, WithdrawRequest,
    },
    decode_observation_frame,
    flows::{FlowInfo, FlowKind, FlowReloadReply, FlowsListReply, UnregisterFlowReply},
    schedules::{
        CreateScheduleRequest, DeleteScheduleReply, ScheduleInfo, ScheduleListReply,
        UpdateScheduleRequest,
    },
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

/// Convert a registered multi-flow entry into a synthetic single-flow `ServerInfo`
/// for reuse by the workflow and chat TUI surfaces.
pub fn flow_to_server_info(flow: &FlowInfo) -> ServerInfo {
    ServerInfo {
        protocol_version: PROTOCOL_VERSION,
        mode: match flow.kind {
            FlowKind::Workflow => ServerMode::Workflow,
            FlowKind::Chat => ServerMode::Chat,
        },
        workflow_name: flow.name.clone(),
        workflow_id: flow.workflow_id.clone(),
        description: flow.description.clone(),
        workflow: flow.workflow.clone(),
        chat: flow.chat.clone(),
        flows: None,
    }
}

#[derive(Clone)]
pub struct HttpClient {
    endpoint: RemoteEndpoint,
    token: Option<String>,
    flow: Option<String>,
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
            flow: None,
            reqwest,
        })
    }

    pub fn with_flow(&self, flow: impl Into<String>) -> Self {
        Self {
            endpoint: self.endpoint.clone(),
            token: self.token.clone(),
            flow: Some(flow.into()),
            reqwest: self.reqwest.clone(),
        }
    }

    pub fn flow(&self) -> Option<&str> {
        self.flow.as_deref()
    }

    fn api_prefix(&self) -> String {
        match &self.flow {
            Some(flow) => format!("/api/v1/flows/{}", encode_query_component(flow)),
            None => "/api/v1".to_owned(),
        }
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
        if let Some(flow) = &self.flow {
            let reply = self.reload_flow(flow, session_id, false).await?;
            return Ok(ReloadReply {
                disposition: reply.disposition,
                server: reply
                    .info
                    .as_deref()
                    .map(|info| Box::new(flow_to_server_info(info))),
                warning: reply.warning,
            });
        }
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

    // --- Multi-flow registry endpoints ---

    pub async fn list_flows(&self) -> Result<FlowsListReply, RemoteError> {
        self.request_json::<(), _>(Method::GET, "/api/v1/flows", None)
            .await
    }

    pub async fn get_flow(&self, flow: &str) -> Result<FlowInfo, RemoteError> {
        self.request_json::<(), _>(
            Method::GET,
            &format!("/api/v1/flows/{}", encode_query_component(flow)),
            None,
        )
        .await
    }

    pub async fn reload_flow(
        &self,
        flow: &str,
        session_id: Option<&str>,
        recompile: bool,
    ) -> Result<FlowReloadReply, RemoteError> {
        let mut path = format!("/api/v1/flows/{}/reload", encode_query_component(flow));
        let mut params = Vec::new();
        if let Some(id) = session_id {
            params.push(format!("session_id={}", encode_query_component(id)));
        }
        if recompile {
            params.push("recompile=true".to_owned());
        }
        if !params.is_empty() {
            path.push('?');
            path.push_str(&params.join("&"));
        }
        self.request_json::<(), _>(Method::POST, &path, None).await
    }

    pub async fn unregister_flow(&self, flow: &str) -> Result<UnregisterFlowReply, RemoteError> {
        self.request_json::<(), _>(
            Method::DELETE,
            &format!("/api/v1/flows/{}", encode_query_component(flow)),
            None,
        )
        .await
    }

    // --- Schedule endpoints ---

    pub async fn list_schedules(
        &self,
        enabled: Option<bool>,
    ) -> Result<ScheduleListReply, RemoteError> {
        let prefix = self.api_prefix();
        let path = match enabled {
            Some(flag) => format!("{prefix}/schedules?enabled={flag}"),
            None => format!("{prefix}/schedules"),
        };
        self.request_json::<(), _>(Method::GET, &path, None).await
    }

    pub async fn get_schedule(&self, id: &str) -> Result<ScheduleInfo, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json::<(), _>(
            Method::GET,
            &format!("{prefix}/schedules/{}", encode_query_component(id)),
            None,
        )
        .await
    }

    pub async fn create_schedule(
        &self,
        request: &CreateScheduleRequest,
    ) -> Result<ScheduleInfo, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json(Method::POST, &format!("{prefix}/schedules"), Some(request))
            .await
    }

    pub async fn update_schedule(
        &self,
        id: &str,
        request: &UpdateScheduleRequest,
    ) -> Result<ScheduleInfo, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json(
            Method::PATCH,
            &format!("{prefix}/schedules/{}", encode_query_component(id)),
            Some(request),
        )
        .await
    }

    pub async fn delete_schedule(&self, id: &str) -> Result<DeleteScheduleReply, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json::<(), _>(
            Method::DELETE,
            &format!("{prefix}/schedules/{}", encode_query_component(id)),
            None,
        )
        .await
    }

    // --- Workflow endpoints ---

    pub async fn list_runs(&self) -> Result<RunsListReply, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json::<(), _>(Method::GET, &format!("{prefix}/runs"), None)
            .await
    }

    pub async fn start_run(&self, request: &StartRunRequest) -> Result<StartRunReply, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json(Method::POST, &format!("{prefix}/runs"), Some(request))
            .await
    }

    pub async fn get_run(&self, run_id: &str) -> Result<RunSummary, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json::<(), _>(Method::GET, &format!("{prefix}/runs/{run_id}"), None)
            .await
    }

    pub async fn get_run_output(&self, run_id: &str) -> Result<RunOutputReply, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json::<(), _>(Method::GET, &format!("{prefix}/runs/{run_id}/output"), None)
            .await
    }

    pub async fn cancel_run(&self, run_id: &str) -> Result<RunSummary, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json::<(), _>(
            Method::POST,
            &format!("{prefix}/runs/{run_id}/cancel"),
            None,
        )
        .await
    }

    // --- Chat endpoints ---

    pub async fn list_sessions(
        &self,
        archived: bool,
        limit: usize,
        after: Option<&str>,
    ) -> Result<SessionListReply, RemoteError> {
        let prefix = self.api_prefix();
        let mut path = format!("{prefix}/sessions?archived={archived}&limit={limit}");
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
        let prefix = self.api_prefix();
        self.request_json(Method::POST, &format!("{prefix}/sessions"), Some(request))
            .await
    }

    pub async fn update_session(
        &self,
        session_id: &str,
        request: &UpdateSessionRequest,
    ) -> Result<SessionInfo, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json(
            Method::PATCH,
            &format!("{prefix}/sessions/{session_id}"),
            Some(request),
        )
        .await
    }

    pub async fn delete_session(
        &self,
        session_id: &str,
    ) -> Result<DeleteSessionReply, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json::<(), _>(
            Method::DELETE,
            &format!("{prefix}/sessions/{session_id}"),
            None,
        )
        .await
    }

    pub async fn session_state(&self, session_id: &str) -> Result<SessionSnapshot, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json::<(), _>(
            Method::GET,
            &format!("{prefix}/sessions/{session_id}/state"),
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
        let prefix = self.api_prefix();
        self.request_json::<(), _>(
            Method::GET,
            &format!("{prefix}/sessions/{session_id}/messages?start={start}&end={end}"),
            None,
        )
        .await
    }

    pub async fn agent_run_page(
        &self,
        run_id: &str,
        start: i64,
        end: i64,
    ) -> Result<AgentRunPageReply, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json::<(), _>(
            Method::GET,
            &format!("{prefix}/agent-runs/{run_id}?start={start}&end={end}"),
            None,
        )
        .await
    }

    pub async fn list_models(&self) -> Result<ModelsListReply, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json::<(), _>(Method::GET, &format!("{prefix}/models"), None)
            .await
    }

    pub async fn select_model(
        &self,
        request: &SelectModelRequest,
    ) -> Result<SelectModelReply, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json(
            Method::POST,
            &format!("{prefix}/models/select"),
            Some(request),
        )
        .await
    }

    pub async fn submit_turn(
        &self,
        session_id: &str,
        request: &SubmitTurnRequest,
    ) -> Result<SubmitTurnReply, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json(
            Method::POST,
            &format!("{prefix}/sessions/{session_id}/turns"),
            Some(request),
        )
        .await
    }

    pub async fn queue_input(
        &self,
        session_id: &str,
        request: &QueueInputRequest,
    ) -> Result<QueueInputReply, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json(
            Method::POST,
            &format!("{prefix}/sessions/{session_id}/queue"),
            Some(request),
        )
        .await
    }

    pub async fn withdraw_queue(
        &self,
        session_id: &str,
        request: &WithdrawRequest,
    ) -> Result<WithdrawReply, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json(
            Method::DELETE,
            &format!("{prefix}/sessions/{session_id}/queue"),
            Some(request),
        )
        .await
    }

    pub async fn steer_input(
        &self,
        session_id: &str,
        request: &SteerInputRequest,
    ) -> Result<SteerInputReply, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json(
            Method::POST,
            &format!("{prefix}/sessions/{session_id}/steer"),
            Some(request),
        )
        .await
    }

    pub async fn withdraw_steer(
        &self,
        session_id: &str,
        request: &WithdrawRequest,
    ) -> Result<WithdrawReply, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json(
            Method::DELETE,
            &format!("{prefix}/sessions/{session_id}/steer"),
            Some(request),
        )
        .await
    }

    pub async fn respond_tool_confirmation(
        &self,
        session_id: &str,
        confirmation_id: &str,
        request: &RespondToolConfirmationRequest,
    ) -> Result<RespondToolConfirmationReply, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json(
            Method::POST,
            &format!("{prefix}/sessions/{session_id}/confirmations/{confirmation_id}"),
            Some(request),
        )
        .await
    }

    pub async fn cancel_session(&self, session_id: &str) -> Result<SessionSnapshot, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json::<(), _>(
            Method::POST,
            &format!("{prefix}/sessions/{session_id}/cancel"),
            None,
        )
        .await
    }

    pub async fn retry_turn(
        &self,
        session_id: &str,
        request: &RetryTurnRequest,
    ) -> Result<SubmitTurnReply, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json(
            Method::POST,
            &format!("{prefix}/sessions/{session_id}/retry"),
            Some(request),
        )
        .await
    }

    pub async fn recover_session(
        &self,
        session_id: &str,
        request: &RecoveryRequest,
    ) -> Result<SessionSnapshot, RemoteError> {
        let prefix = self.api_prefix();
        self.request_json(
            Method::POST,
            &format!("{prefix}/sessions/{session_id}/recovery"),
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
    use hyper::{
        Response, StatusCode, body::Incoming, server::conn::http1 as server_http1,
        service::service_fn,
    };
    use mf_protocol::{
        ObservationFrameKind, ObservationRunInfo, ReloadDisposition, ServerMode,
        chat::{
            AgentRunSummaryDto, LivePreviewSnapshot, ModelInfoDto, RecoveryAction, SessionEvent,
            SessionEventEnvelope, SessionPhase,
        },
        encode_observation_frame,
        workflow::RunState,
    };
    use std::convert::Infallible;
    use std::io::{Read, Write};

    fn sample_schedule() -> ScheduleInfo {
        ScheduleInfo {
            id: "sched-1".into(),
            name: Some("Hourly".into()),
            flow: "demo".into(),
            expr: "@hourly".into(),
            timezone: None,
            enabled: true,
            state: mf_protocol::schedules::ScheduleState::Active,
            target: mf_protocol::schedules::ScheduleTarget::Workflow {
                inputs: serde_json::Map::new(),
            },
            created_at_ms: 100,
            updated_at_ms: 100,
            next_window_start_ms: Some(200),
            next_window_end_ms: Some(200),
            planned_fire_at_ms: Some(200),
            last_fire_at_ms: None,
            last_run_id: None,
            last_session_id: None,
            last_turn_id: None,
            last_status: None,
            last_error: None,
            run_count: 0,
        }
    }

    fn sample_run() -> RunSummary {
        RunSummary {
            run_id: "run-1".into(),
            flow: None,
            workflow_id: "wf-1".into(),
            state: RunState::Running,
            created_at_ms: 1,
            finished_at_ms: None,
            elapsed_ms: 10,
            exit_code: None,
            signal: None,
            inputs: vec![],
            error: None,
            capture_error: None,
        }
    }

    fn sample_session() -> SessionInfo {
        SessionInfo {
            id: "sess-1".into(),
            profile: "default".into(),
            title: "Chat".into(),
            title_source: "user".into(),
            title_revision: 1,
            system: None,
            archived: false,
            created_at: 1,
            updated_at: 2,
            next_sequence: 0,
            context_revision: 0,
        }
    }

    fn sample_snapshot() -> SessionSnapshot {
        SessionSnapshot {
            session: sample_session(),
            flow: None,
            revision: 1,
            event_seq: 7,
            history_version: 1,
            phase: SessionPhase::Ready,
            active_invocation: None,
            active_prompt: None,
            active_placement: None,
            elapsed_ms: None,
            compacting: false,
            can_steer: false,
            context_tokens: None,
            detail: None,
            preview: LivePreviewSnapshot::default(),
            retained: None,
            followups: vec![],
            steering: vec![],
            returned: vec![],
            observation: None,
            tool_executions: BTreeMap::new(),
            pending_confirmations: vec![],
        }
    }

    fn sample_agent_run_summary() -> AgentRunSummaryDto {
        AgentRunSummaryDto {
            id: "agent-1".into(),
            turn_id: "turn-1".into(),
            parent_run_id: None,
            parent_model_call_id: "mc-1".into(),
            parent_tool_call_id: "tc-1".into(),
            agent_name: "helper".into(),
            model: Some("gpt-4".into()),
            depth: 1,
            state: "succeeded".into(),
            started_at: 1,
            finished_at: Some(2),
            duration_ms: Some(10),
            error: None,
            message_count: 0,
            assistant_rounds: 1,
            tool_call_count: 0,
            child_run_count: 0,
            input_tokens: 1,
            output_tokens: 1,
            total_tokens: 2,
            llm_calls: 1,
        }
    }

    fn json_response<T: Serialize>(status: StatusCode, body: &T) -> Response<Full<Bytes>> {
        Response::builder()
            .status(status)
            .header(CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(serde_json::to_vec(body).unwrap())))
            .unwrap()
    }

    fn text_response(status: StatusCode, body: &'static str) -> Response<Full<Bytes>> {
        Response::builder()
            .status(status)
            .header(CONTENT_TYPE, "text/plain")
            .body(Full::new(Bytes::from_static(body.as_bytes())))
            .unwrap()
    }

    async fn mock_router(
        req: Request<Incoming>,
        expected_auth: Option<String>,
    ) -> Result<Response<Full<Bytes>>, Infallible> {
        if let Some(expected) = expected_auth.as_deref() {
            let got = req
                .headers()
                .get(AUTHORIZATION)
                .and_then(|v| v.to_str().ok());
            if got != Some(expected) {
                return Ok(json_response(
                    StatusCode::UNAUTHORIZED,
                    &ErrorReply {
                        code: ErrorCode::Unauthorized,
                        message: "missing or invalid token".into(),
                    },
                ));
            }
        }
        let method = req.method().clone();
        let path = req.uri().path().to_owned();
        let query = req.uri().query().unwrap_or_default().to_owned();
        let _body = req.into_body().collect().await;

        let resp = match (method.as_str(), path.as_str()) {
            ("GET", "/api/v1/health") => json_response(
                StatusCode::OK,
                &HealthReply {
                    protocol_version: PROTOCOL_VERSION,
                    mode: ServerMode::Workflow,
                },
            ),
            ("GET", "/api/v1/server") => json_response(
                StatusCode::OK,
                &ServerInfo {
                    protocol_version: PROTOCOL_VERSION,
                    mode: ServerMode::Workflow,
                    workflow_name: "demo".into(),
                    workflow_id: "wf-1".into(),
                    description: serde_json::json!({}),
                    workflow: None,
                    chat: None,
                    flows: None,
                },
            ),
            ("POST", "/api/v1/reload") => {
                let warning = if query.contains("session_id=sess%201%2F2") {
                    Some("session-reload".into())
                } else {
                    None
                };
                json_response(
                    StatusCode::OK,
                    &ReloadReply {
                        disposition: ReloadDisposition::Completed,
                        server: None,
                        warning,
                    },
                )
            }
            ("POST", "/api/v1/ws-ticket") => json_response(
                StatusCode::OK,
                &WsTicketReply {
                    ticket: "ticket-1".into(),
                    expires_in_secs: 60,
                },
            ),
            ("GET", "/api/v1/runs") => json_response(
                StatusCode::OK,
                &RunsListReply {
                    runs: vec![sample_run()],
                },
            ),
            ("POST", "/api/v1/runs") => {
                json_response(StatusCode::OK, &StartRunReply { run: sample_run() })
            }
            ("GET", "/api/v1/runs/run-1") => json_response(StatusCode::OK, &sample_run()),
            ("GET", "/api/v1/runs/missing") => json_response(
                StatusCode::NOT_FOUND,
                &ErrorReply {
                    code: ErrorCode::NotFound,
                    message: "run not found".into(),
                },
            ),
            ("GET", "/api/v1/runs/plain-err") => {
                text_response(StatusCode::BAD_GATEWAY, "upstream unavailable")
            }
            ("GET", "/api/v1/runs/empty-err") => {
                text_response(StatusCode::INTERNAL_SERVER_ERROR, "")
            }
            ("GET", "/api/v1/runs/bad-json") => text_response(StatusCode::OK, "not-json"),
            ("GET", "/api/v1/runs/run-1/output") => json_response(
                StatusCode::OK,
                &RunOutputReply {
                    run_id: "run-1".into(),
                    stdout: "out".into(),
                    stderr: "err".into(),
                    capture_error: None,
                },
            ),
            ("POST", "/api/v1/runs/run-1/cancel") => json_response(StatusCode::OK, &sample_run()),
            ("GET", "/api/v1/sessions") => {
                let next_after = if query.contains("after=cursor%2F1%3Fa%3Db") {
                    Some("next-page".into())
                } else {
                    None
                };
                json_response(
                    StatusCode::OK,
                    &SessionListReply {
                        sessions: vec![sample_session()],
                        next_after,
                    },
                )
            }
            ("POST", "/api/v1/sessions") => json_response(StatusCode::OK, &sample_session()),
            ("PATCH", "/api/v1/sessions/sess-1") => {
                json_response(StatusCode::OK, &sample_session())
            }
            ("DELETE", "/api/v1/sessions/sess-1") => json_response(
                StatusCode::OK,
                &DeleteSessionReply {
                    id: "sess-1".into(),
                    removed: true,
                    title: Some("Sample".into()),
                },
            ),
            ("GET", "/api/v1/sessions/sess-1/state") => {
                json_response(StatusCode::OK, &sample_snapshot())
            }
            ("GET", "/api/v1/sessions/sess-1/messages") => {
                json_response(StatusCode::OK, &DisplayPageReply::default())
            }
            ("GET", "/api/v1/agent-runs/agent-1") => json_response(
                StatusCode::OK,
                &AgentRunPageReply {
                    run: sample_agent_run_summary(),
                    range_start: 0,
                    range_end: 0,
                    messages: vec![],
                    unfinished: vec![],
                    usages: vec![],
                    children: vec![],
                },
            ),
            ("GET", "/api/v1/models") => json_response(
                StatusCode::OK,
                &ModelsListReply {
                    models: vec![ModelInfoDto {
                        id: "gpt-4".into(),
                        context_window: Some(128_000),
                        owned_by: None,
                    }],
                },
            ),
            ("POST", "/api/v1/models/select") => json_response(
                StatusCode::OK,
                &SelectModelReply {
                    model: Some("gpt-4".into()),
                    context_window: Some(128_000),
                    warning: None,
                },
            ),
            ("POST", "/api/v1/sessions/sess-1/turns") => json_response(
                StatusCode::OK,
                &SubmitTurnReply::Queued {
                    id: 1,
                    snapshot: Box::new(sample_snapshot()),
                },
            ),
            ("POST", "/api/v1/sessions/sess-1/queue") => json_response(
                StatusCode::OK,
                &QueueInputReply {
                    id: 2,
                    snapshot: Box::new(sample_snapshot()),
                },
            ),
            ("DELETE", "/api/v1/sessions/sess-1/queue") => json_response(
                StatusCode::OK,
                &WithdrawReply {
                    text: Some("next".into()),
                    snapshot: Box::new(sample_snapshot()),
                },
            ),
            ("POST", "/api/v1/sessions/sess-1/steer") => json_response(
                StatusCode::OK,
                &SteerInputReply {
                    id: 3,
                    snapshot: Box::new(sample_snapshot()),
                },
            ),
            ("DELETE", "/api/v1/sessions/sess-1/steer") => json_response(
                StatusCode::OK,
                &WithdrawReply {
                    text: Some("steer".into()),
                    snapshot: Box::new(sample_snapshot()),
                },
            ),
            ("POST", "/api/v1/sessions/sess-1/cancel") => {
                json_response(StatusCode::OK, &sample_snapshot())
            }
            ("POST", "/api/v1/sessions/sess-1/retry") => json_response(
                StatusCode::OK,
                &SubmitTurnReply::Queued {
                    id: 4,
                    snapshot: Box::new(sample_snapshot()),
                },
            ),
            ("POST", "/api/v1/sessions/sess-1/recovery") => {
                json_response(StatusCode::OK, &sample_snapshot())
            }
            ("GET", "/api/v1/schedules") => json_response(
                StatusCode::OK,
                &ScheduleListReply {
                    server_time_ms: 1_000,
                    schedules: vec![sample_schedule()],
                },
            ),
            ("POST", "/api/v1/schedules") => json_response(StatusCode::CREATED, &sample_schedule()),
            ("GET", "/api/v1/schedules/sched-1") => {
                json_response(StatusCode::OK, &sample_schedule())
            }
            ("PATCH", "/api/v1/schedules/sched-1") => {
                let mut paused = sample_schedule();
                paused.enabled = false;
                paused.state = mf_protocol::schedules::ScheduleState::Paused;
                json_response(StatusCode::OK, &paused)
            }
            ("DELETE", "/api/v1/schedules/sched-1") => json_response(
                StatusCode::OK,
                &DeleteScheduleReply {
                    id: "sched-1".into(),
                    removed: true,
                },
            ),
            _ => json_response(
                StatusCode::NOT_FOUND,
                &ErrorReply {
                    code: ErrorCode::NotFound,
                    message: format!("unexpected route {method} {path}"),
                },
            ),
        };
        Ok(resp)
    }

    async fn spawn_tcp_http_server(
        expected_auth: Option<String>,
    ) -> (RemoteEndpoint, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let auth = expected_auth.clone();
                tokio::spawn(async move {
                    let _ = server_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |req| mock_router(req, auth.clone())),
                        )
                        .await;
                });
            }
        });
        let endpoint = RemoteEndpoint::parse(&format!("http://{addr}")).unwrap();
        (endpoint, task)
    }

    async fn spawn_unix_http_server(
        path: PathBuf,
        expected_auth: Option<String>,
    ) -> (RemoteEndpoint, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let auth = expected_auth.clone();
                tokio::spawn(async move {
                    let _ = server_http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            service_fn(move |req| mock_router(req, auth.clone())),
                        )
                        .await;
                });
            }
        });
        (RemoteEndpoint::Unix(path), task)
    }

    async fn wait_for_event(
        handle: &WsClientHandle,
        mut predicate: impl FnMut(&RemoteEvent) -> bool,
    ) -> RemoteEvent {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(event) = handle.try_recv()
                && predicate(&event)
            {
                return event;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for expected WebSocket event"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[test]
    fn parses_http_https_and_unix_endpoints() {
        let http = RemoteEndpoint::parse("http://127.0.0.1:8787").unwrap();
        assert_eq!(http.display_label(), "127.0.0.1:8787");
        assert_eq!(http.ws_url().unwrap(), "ws://127.0.0.1:8787/api/v1/ws");

        let https = RemoteEndpoint::parse("https://mf.example.com").unwrap();
        assert_eq!(https.display_label(), "mf.example.com");
        assert_eq!(https.ws_url().unwrap(), "wss://mf.example.com/api/v1/ws");

        let unix = RemoteEndpoint::parse("unix:///tmp/mf.sock").unwrap();
        assert_eq!(unix, RemoteEndpoint::Unix(PathBuf::from("/tmp/mf.sock")));
        assert_eq!(unix.display_label(), "unix:/tmp/mf.sock");
        assert_eq!(unix.ws_url().unwrap(), "ws://localhost/api/v1/ws");

        assert!(matches!(
            RemoteEndpoint::parse("   "),
            Err(RemoteError::Endpoint { .. })
        ));
        assert!(matches!(
            RemoteEndpoint::parse("not a url"),
            Err(RemoteError::Endpoint { .. })
        ));
        assert!(matches!(
            RemoteEndpoint::parse("ftp://example.com"),
            Err(RemoteError::Endpoint { .. })
        ));
        assert!(matches!(
            RemoteEndpoint::parse("unix://"),
            Err(RemoteError::Endpoint { .. })
        ));

        let base = Url::parse("http://127.0.0.1:8080").unwrap();
        assert!(matches!(
            join_url(&base, "http://["),
            Err(RemoteError::Endpoint { .. })
        ));
        assert_eq!(
            encode_query_component("abc-123_4.5~ /?&=%"),
            "abc-123_4.5~%20%2F%3F%26%3D%25"
        );
    }

    #[tokio::test]
    async fn http_client_covers_tcp_endpoints_and_error_paths() {
        let (endpoint, server) = spawn_tcp_http_server(Some("Bearer secret-tok".into())).await;
        let client = HttpClient::new(endpoint.clone(), Some("secret-tok".into())).unwrap();
        assert_eq!(client.endpoint(), &endpoint);
        assert_eq!(client.token(), Some("secret-tok"));

        assert_eq!(
            client.health().await.unwrap().protocol_version,
            PROTOCOL_VERSION
        );
        assert_eq!(client.server_info().await.unwrap().workflow_name, "demo");
        assert!(client.reload().await.unwrap().warning.is_none());
        assert_eq!(
            client
                .reload_with_session(Some("sess 1/2"))
                .await
                .unwrap()
                .warning
                .as_deref(),
            Some("session-reload")
        );
        assert_eq!(client.ws_ticket().await.unwrap().ticket, "ticket-1");
        assert_eq!(client.list_runs().await.unwrap().runs.len(), 1);
        assert_eq!(
            client
                .start_run(&StartRunRequest::default())
                .await
                .unwrap()
                .run
                .run_id,
            "run-1"
        );
        assert_eq!(client.get_run("run-1").await.unwrap().run_id, "run-1");
        assert_eq!(client.get_run_output("run-1").await.unwrap().stdout, "out");
        assert_eq!(client.cancel_run("run-1").await.unwrap().run_id, "run-1");

        let sessions = client
            .list_sessions(true, 20, Some("cursor/1?a=b"))
            .await
            .unwrap();
        assert_eq!(sessions.next_after.as_deref(), Some("next-page"));
        assert_eq!(
            client
                .create_session(&CreateSessionRequest::default())
                .await
                .unwrap()
                .id,
            "sess-1"
        );
        assert_eq!(
            client
                .update_session(
                    "sess-1",
                    &UpdateSessionRequest {
                        title: Some("Renamed".into()),
                        archived: Some(true),
                    },
                )
                .await
                .unwrap()
                .id,
            "sess-1"
        );
        let deleted = client.delete_session("sess-1").await.unwrap();
        assert_eq!(deleted.id, "sess-1");
        assert!(deleted.removed);
        assert_eq!(deleted.title.as_deref(), Some("Sample"));
        assert_eq!(client.session_state("sess-1").await.unwrap().event_seq, 7);
        assert_eq!(
            client
                .display_page("sess-1", 0, 10)
                .await
                .unwrap()
                .range_start,
            0
        );
        assert_eq!(
            client
                .agent_run_page("agent-1", 0, 10)
                .await
                .unwrap()
                .run
                .id,
            "agent-1"
        );
        assert_eq!(client.list_models().await.unwrap().models.len(), 1);
        assert_eq!(
            client
                .select_model(&SelectModelRequest {
                    model: "gpt-4".into(),
                })
                .await
                .unwrap()
                .model
                .as_deref(),
            Some("gpt-4")
        );
        assert!(matches!(
            client
                .submit_turn(
                    "sess-1",
                    &SubmitTurnRequest {
                        prompt: "hi".into(),
                        expected_revision: None,
                        queue_if_busy: false,
                        client_id: None,
                    },
                )
                .await
                .unwrap(),
            SubmitTurnReply::Queued { id: 1, .. }
        ));
        assert_eq!(
            client
                .queue_input(
                    "sess-1",
                    &QueueInputRequest {
                        text: "next".into(),
                        expected_revision: None,
                        client_id: None,
                    },
                )
                .await
                .unwrap()
                .id,
            2
        );
        assert_eq!(
            client
                .withdraw_queue("sess-1", &WithdrawRequest::default())
                .await
                .unwrap()
                .text
                .as_deref(),
            Some("next")
        );
        assert_eq!(
            client
                .steer_input(
                    "sess-1",
                    &SteerInputRequest {
                        text: "steer".into(),
                        expected_revision: None,
                        client_id: None,
                    },
                )
                .await
                .unwrap()
                .id,
            3
        );
        assert_eq!(
            client
                .withdraw_steer("sess-1", &WithdrawRequest::default())
                .await
                .unwrap()
                .text
                .as_deref(),
            Some("steer")
        );
        assert_eq!(client.cancel_session("sess-1").await.unwrap().revision, 1);
        assert!(matches!(
            client
                .retry_turn("sess-1", &RetryTurnRequest::default())
                .await
                .unwrap(),
            SubmitTurnReply::Queued { id: 4, .. }
        ));
        assert_eq!(
            client
                .recover_session(
                    "sess-1",
                    &RecoveryRequest {
                        action: RecoveryAction::Save,
                        expected_revision: None,
                    },
                )
                .await
                .unwrap()
                .revision,
            1
        );
        assert_eq!(
            client
                .list_schedules(Some(true))
                .await
                .unwrap()
                .schedules
                .len(),
            1
        );
        assert_eq!(client.get_schedule("sched-1").await.unwrap().id, "sched-1");
        assert_eq!(
            client
                .create_schedule(&CreateScheduleRequest {
                    flow: None,
                    name: Some("Hourly".into()),
                    expr: "@hourly".into(),
                    timezone: None,
                    enabled: true,
                    inputs: None,
                    prompt: None,
                    session_id: None,
                    queue_if_busy: false,
                })
                .await
                .unwrap()
                .id,
            "sched-1"
        );
        assert!(
            !client
                .update_schedule(
                    "sched-1",
                    &UpdateScheduleRequest {
                        enabled: Some(false),
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
                .enabled
        );
        assert!(client.delete_schedule("sched-1").await.unwrap().removed);

        // Structured JSON API error, plain-text error, empty-body error, and invalid JSON.
        assert!(matches!(
            client.get_run("missing").await,
            Err(RemoteError::Api {
                code: ErrorCode::NotFound,
                ..
            })
        ));
        assert!(matches!(
            client.get_run("plain-err").await,
            Err(RemoteError::Http { message }) if message == "HTTP 502: upstream unavailable"
        ));
        assert!(matches!(
            client.get_run("empty-err").await,
            Err(RemoteError::Http { message }) if message == "HTTP 500"
        ));
        assert!(matches!(
            client.get_run("bad-json").await,
            Err(RemoteError::Json { .. })
        ));

        // Unauthorized when token is omitted.
        let unauth = HttpClient::new(endpoint, None).unwrap();
        assert_eq!(unauth.token(), None);
        assert!(matches!(
            unauth.health().await,
            Err(RemoteError::Api {
                code: ErrorCode::Unauthorized,
                ..
            })
        ));

        server.abort();
    }

    #[tokio::test]
    async fn http_client_reports_protocol_mismatch_and_tcp_transport_errors() {
        // Protocol mismatch from /api/v1/server.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let _ = server_http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(|_req: Request<Incoming>| async move {
                            Ok::<_, Infallible>(json_response(
                                StatusCode::OK,
                                &ServerInfo {
                                    protocol_version: PROTOCOL_VERSION + 9,
                                    mode: ServerMode::Workflow,
                                    workflow_name: "demo".into(),
                                    workflow_id: "wf-1".into(),
                                    description: serde_json::json!({}),
                                    workflow: None,
                                    chat: None,
                                    flows: None,
                                },
                            ))
                        }),
                    )
                    .await;
            }
        });
        let client = HttpClient::new(
            RemoteEndpoint::parse(&format!("http://{addr}")).unwrap(),
            None,
        )
        .unwrap();
        assert!(matches!(
            client.server_info().await,
            Err(RemoteError::ProtocolMismatch {
                server: s,
                client: PROTOCOL_VERSION,
            }) if s == PROTOCOL_VERSION + 9
        ));
        server.abort();

        // Connection refused (send error).
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_addr = dead.local_addr().unwrap();
        drop(dead);
        let dead_client = HttpClient::new(
            RemoteEndpoint::parse(&format!("http://{dead_addr}")).unwrap(),
            None,
        )
        .unwrap();
        assert!(matches!(
            dead_client.health().await,
            Err(RemoteError::Http { .. })
        ));

        // Truncated HTTP body triggers response.bytes() error.
        let trunc_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let trunc_addr = trunc_listener.local_addr().unwrap();
        let thread = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = trunc_listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nshort");
                let _ = stream.flush();
            }
        });
        let trunc_client = HttpClient::new(
            RemoteEndpoint::parse(&format!("http://{trunc_addr}")).unwrap(),
            None,
        )
        .unwrap();
        assert!(matches!(
            trunc_client.health().await,
            Err(RemoteError::Http { .. })
        ));
        thread.join().unwrap();
    }

    #[tokio::test]
    async fn http_client_covers_unix_socket_requests_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("h.sock");
        let (endpoint, server) = spawn_unix_http_server(sock, Some("Bearer unix-tok".into())).await;
        let client = HttpClient::new(endpoint, Some("unix-tok".into())).unwrap();

        assert_eq!(
            client.health().await.unwrap().protocol_version,
            PROTOCOL_VERSION
        );
        assert_eq!(
            client
                .start_run(&StartRunRequest::default())
                .await
                .unwrap()
                .run
                .run_id,
            "run-1"
        );
        server.abort();

        // Nonexistent Unix socket path -> connect error.
        let missing =
            HttpClient::new(RemoteEndpoint::Unix(dir.path().join("none.sock")), None).unwrap();
        assert!(matches!(
            missing.health().await,
            Err(RemoteError::Http { .. })
        ));

        // Unix socket that accepts and immediately closes -> send_request error.
        let close_sock = dir.path().join("c.sock");
        let close_listener = std::os::unix::net::UnixListener::bind(&close_sock).unwrap();
        let close_thread = std::thread::spawn(move || {
            let _ = close_listener.accept();
        });
        let close_client = HttpClient::new(RemoteEndpoint::Unix(close_sock), None).unwrap();
        assert!(matches!(
            close_client.health().await,
            Err(RemoteError::Http { .. })
        ));
        close_thread.join().unwrap();

        // Unix socket returning truncated body -> body collect error.
        let trunc_sock = dir.path().join("t.sock");
        let trunc_listener = std::os::unix::net::UnixListener::bind(&trunc_sock).unwrap();
        let trunc_thread = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = trunc_listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nshort");
                let _ = stream.flush();
            }
        });
        let trunc_client = HttpClient::new(RemoteEndpoint::Unix(trunc_sock), None).unwrap();
        assert!(matches!(
            trunc_client.health().await,
            Err(RemoteError::Http { .. })
        ));
        trunc_thread.join().unwrap();
    }

    #[test]
    fn update_cursors_tracks_session_and_observation_positions() {
        let subs = Arc::new(Mutex::new(SubscriptionTracker::default()));
        let target = ObservationTarget::Run {
            run_id: "run-1".into(),
        };
        {
            let mut guard = subs.lock().unwrap();
            guard.sessions.insert("sess-1".into(), None);
            guard.observations.insert(target.clone(), None);
        }

        update_cursors(
            &subs,
            &WsServerMessage::SessionSnapshot {
                snapshot: Box::new(sample_snapshot()),
            },
        );
        assert_eq!(subs.lock().unwrap().sessions.get("sess-1"), Some(&Some(7)));

        update_cursors(
            &subs,
            &WsServerMessage::SessionEvent {
                envelope: Box::new(SessionEventEnvelope {
                    session_id: "sess-1".into(),
                    seq: 12,
                    revision: 2,
                    event: SessionEvent::SessionUpdated {
                        session: sample_session(),
                    },
                }),
            },
        );
        assert_eq!(subs.lock().unwrap().sessions.get("sess-1"), Some(&Some(12)));

        let mut run_info = ObservationRunInfo {
            run_id: "run-1".into(),
            workflow_id: "wf-1".into(),
            started_at_ms: 1,
            finished_at_ms: None,
            exit_code: None,
            signal: None,
            elapsed_ms: 10,
            truncated: false,
            last_obs_seq: 5,
        };
        update_cursors(
            &subs,
            &WsServerMessage::ObservationStarted {
                target: target.clone(),
                run: run_info.clone(),
                description: None,
            },
        );
        assert_eq!(
            subs.lock().unwrap().observations.get(&target),
            Some(&Some(0))
        );

        // Nonzero cursor stays intact when server reports nonzero last_obs_seq.
        subs.lock()
            .unwrap()
            .observations
            .insert(target.clone(), Some(3));
        update_cursors(
            &subs,
            &WsServerMessage::ObservationStarted {
                target: target.clone(),
                run: run_info.clone(),
                description: None,
            },
        );
        assert_eq!(
            subs.lock().unwrap().observations.get(&target),
            Some(&Some(3))
        );

        // Resets to 0 when server reports last_obs_seq == 0.
        run_info.last_obs_seq = 0;
        update_cursors(
            &subs,
            &WsServerMessage::ObservationStarted {
                target: target.clone(),
                run: run_info,
                description: None,
            },
        );
        assert_eq!(
            subs.lock().unwrap().observations.get(&target),
            Some(&Some(0))
        );

        // Unrelated message leaves cursors unchanged.
        update_cursors(&subs, &WsServerMessage::Pong { nonce: 99 });
        assert_eq!(
            subs.lock().unwrap().observations.get(&target),
            Some(&Some(0))
        );
    }

    #[tokio::test]
    async fn ws_client_handles_messages_ping_binary_reconnect_and_unix_socket() {
        // 1. TCP WebSocket: ping/pong, invalid text/binary, valid text/binary, Close -> reconnect + replay.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_pong = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen_replay = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pong_flag = Arc::clone(&seen_pong);
        let replay_flag = Arc::clone(&seen_replay);

        let server = tokio::spawn(async move {
            // Connection 1: send invalid + valid text/binary, Ping, Pong, then Close.
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await
            {
                let _ = ws.next().await; // Hello
                let _ = ws.send(WsMessage::Text("not-json".into())).await;
                let _ = ws.send(WsMessage::Binary(vec![0, 1].into())).await;
                let _ = ws.send(WsMessage::Pong(vec![1].into())).await;
                let _ = ws.send(WsMessage::Ping(vec![9, 8].into())).await;
                let welcome = serde_json::to_string(&WsServerMessage::Welcome {
                    protocol_version: PROTOCOL_VERSION,
                    mode: ServerMode::Workflow,
                    client_id: "c1".into(),
                })
                .unwrap();
                let _ = ws.send(WsMessage::Text(welcome.into())).await;
                let bin = encode_observation_frame(&BinaryObservationFrame {
                    kind: ObservationFrameKind::Logs,
                    target: ObservationTarget::Run {
                        run_id: "run-1".into(),
                    },
                    run_id: "run-1".into(),
                    obs_seq: 4,
                    payload: vec![1, 2, 3],
                })
                .unwrap();
                let _ = ws.send(WsMessage::Binary(bin.into())).await;

                // Drain client messages until Pong is seen.
                let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                while tokio::time::Instant::now() < deadline {
                    match tokio::time::timeout(Duration::from_millis(500), ws.next()).await {
                        Ok(Some(Ok(WsMessage::Pong(_)))) => {
                            pong_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            break;
                        }
                        Ok(Some(Ok(_))) => continue,
                        _ => break,
                    }
                }
                let _ = ws.send(WsMessage::Close(None)).await;
            }

            // Connection 2: verify replayed subscriptions after reconnect, then drop abruptly.
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await
            {
                let mut replayed_runs = false;
                for _ in 0..5 {
                    let Ok(Some(Ok(WsMessage::Text(text)))) =
                        tokio::time::timeout(Duration::from_secs(1), ws.next()).await
                    else {
                        break;
                    };
                    if let Ok(WsClientMessage::SubscribeRuns) = serde_json::from_str(&text) {
                        replayed_runs = true;
                        break;
                    }
                }
                replay_flag.store(replayed_runs, std::sync::atomic::Ordering::SeqCst);
                // Drop without Close frame to exercise EOF disconnect branch.
            }
        });

        let endpoint = RemoteEndpoint::parse(&format!("http://{addr}")).unwrap();
        let handle = WsClientHandle::spawn(
            &tokio::runtime::Handle::current(),
            endpoint,
            Some("tok".into()),
        );
        assert!(!handle.client_id().is_empty());
        handle.subscribe_runs();
        handle.subscribe_session("sess-1".into(), Some(1));
        handle.subscribe_observation(
            ObservationTarget::Run {
                run_id: "run-1".into(),
            },
            true,
            None,
        );
        handle.ack_returned("sess-1".into(), 1);

        wait_for_event(&handle, |ev| {
            matches!(
                ev,
                RemoteEvent::Message(msg) if matches!(**msg, WsServerMessage::Welcome { .. })
            )
        })
        .await;
        let frame_ev =
            wait_for_event(&handle, |ev| matches!(ev, RemoteEvent::ObservationFrame(_))).await;
        assert!(matches!(
            frame_ev,
            RemoteEvent::ObservationFrame(frame) if frame.obs_seq == 4
        ));
        wait_for_event(&handle, |ev| {
            matches!(
                ev,
                RemoteEvent::Connection(ConnectionState::Reconnecting { .. })
            )
        })
        .await;
        wait_for_event(&handle, |ev| {
            matches!(ev, RemoteEvent::Connection(ConnectionState::Connected))
        })
        .await;
        wait_for_event(&handle, |ev| {
            matches!(
                ev,
                RemoteEvent::Connection(ConnectionState::Reconnecting { .. })
            )
        })
        .await;

        handle.unsubscribe_session("sess-1");
        handle.subscribe_observation(
            ObservationTarget::Run {
                run_id: "run-1".into(),
            },
            false,
            None,
        );
        drop(handle);
        let _ = server.await;
        assert!(seen_pong.load(std::sync::atomic::Ordering::SeqCst));
        assert!(seen_replay.load(std::sync::atomic::Ordering::SeqCst));

        // 2. Unix socket WebSocket: connect, receive frame, and close cleanly on Drop.
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("w.sock");
        let unix_listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let unix_server = tokio::spawn(async move {
            if let Ok((stream, _)) = unix_listener.accept().await
                && let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await
            {
                let _ = ws.next().await; // Hello
                let pong = serde_json::to_string(&WsServerMessage::Pong { nonce: 7 }).unwrap();
                let _ = ws.send(WsMessage::Text(pong.into())).await;
                let _ = ws.next().await; // Close from client drop
            }
        });
        let unix_handle = WsClientHandle::spawn(
            &tokio::runtime::Handle::current(),
            RemoteEndpoint::Unix(sock),
            Some("unix-tok".into()),
        );
        wait_for_event(&unix_handle, |ev| {
            matches!(
                ev,
                RemoteEvent::Message(msg) if matches!(**msg, WsServerMessage::Pong { nonce: 7 })
            )
        })
        .await;
        drop(unix_handle);
        let _ = unix_server.await;

        // 3. Reconnect backoff on connect failure (TCP closed port + missing Unix socket).
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_addr = dead.local_addr().unwrap();
        drop(dead);
        let dead_handle = WsClientHandle::spawn(
            &tokio::runtime::Handle::current(),
            RemoteEndpoint::parse(&format!("http://{dead_addr}")).unwrap(),
            None,
        );
        wait_for_event(&dead_handle, |ev| {
            matches!(
                ev,
                RemoteEvent::Connection(ConnectionState::Reconnecting { attempt: 2, .. })
            )
        })
        .await;
        drop(dead_handle);

        let missing_unix =
            connect_ws(&RemoteEndpoint::Unix(dir.path().join("no.sock")), None).await;
        assert!(missing_unix.is_err());
    }

    #[tokio::test]
    async fn ws_loop_exits_when_event_receiver_is_dropped() {
        for send_binary in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                if let Ok((stream, _)) = listener.accept().await
                    && let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await
                {
                    let _ = ws.next().await; // Hello
                    let _ = ready_rx.await;
                    if send_binary {
                        let bin = encode_observation_frame(&BinaryObservationFrame {
                            kind: ObservationFrameKind::Traces,
                            target: ObservationTarget::Run {
                                run_id: "r1".into(),
                            },
                            run_id: "r1".into(),
                            obs_seq: 1,
                            payload: vec![1],
                        })
                        .unwrap();
                        let _ = ws.send(WsMessage::Binary(bin.into())).await;
                    } else {
                        let msg =
                            serde_json::to_string(&WsServerMessage::Pong { nonce: 1 }).unwrap();
                        let _ = ws.send(WsMessage::Text(msg.into())).await;
                    }
                }
            });

            let (_cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel();
            let (event_tx, event_rx) = std::sync::mpsc::channel();
            let (_shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
            let subs = Arc::new(Mutex::new(SubscriptionTracker::default()));
            let endpoint = RemoteEndpoint::parse(&format!("http://{addr}")).unwrap();

            let loop_task = tokio::spawn(ws_loop(
                endpoint,
                None,
                "client-drop".into(),
                subs,
                cmd_rx,
                event_tx,
                shutdown_rx,
            ));

            // Wait for Connected, then drop event_rx so the next send fails and ws_loop returns.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                if let Ok(RemoteEvent::Connection(ConnectionState::Connected)) = event_rx.try_recv()
                {
                    break;
                }
                assert!(tokio::time::Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            drop(event_rx);
            let _ = ready_tx.send(());
            tokio::time::timeout(Duration::from_secs(2), loop_task)
                .await
                .unwrap()
                .unwrap();
            let _ = server.await;
        }
    }

    #[tokio::test]
    async fn http_client_flow_scoped_and_registry_endpoints() {
        use hyper::{
            Response, StatusCode, header::CONTENT_TYPE, server::conn::http1, service::service_fn,
        };
        use hyper_util::rt::TokioIo;
        use std::convert::Infallible;

        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_srv = Arc::clone(&seen);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let seen_conn = Arc::clone(&seen_srv);
                tokio::spawn(async move {
                    let service = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                        let seen_req = Arc::clone(&seen_conn);
                        async move {
                            let pq = req
                                .uri()
                                .path_and_query()
                                .map(|v| v.as_str().to_owned())
                                .unwrap_or_default();
                            seen_req
                                .lock()
                                .unwrap()
                                .push(format!("{} {pq}", req.method()));
                            let body = match (req.method().as_str(), req.uri().path()) {
                                ("GET", "/api/v1/flows") => {
                                    serde_json::to_string(&FlowsListReply { flows: vec![] })
                                        .unwrap()
                                }
                                ("GET", "/api/v1/flows/alpha") => {
                                    serde_json::to_string(&FlowInfo {
                                        name: "alpha".into(),
                                        kind: FlowKind::Workflow,
                                        executable: "/tmp/alpha".into(),
                                        definition: None,
                                        workflow_id: "wf-a".into(),
                                        description: serde_json::json!({}),
                                        workflow: None,
                                        chat: None,
                                        registered_at_ms: 1,
                                    })
                                    .unwrap()
                                }
                                ("POST", "/api/v1/flows/alpha/reload") => {
                                    serde_json::to_string(&FlowReloadReply {
                                        flow: "alpha".into(),
                                        disposition: mf_protocol::ReloadDisposition::Completed,
                                        info: None,
                                        warning: Some("ok".into()),
                                    })
                                    .unwrap()
                                }
                                ("DELETE", "/api/v1/flows/alpha") => {
                                    serde_json::to_string(&UnregisterFlowReply {
                                        name: "alpha".into(),
                                        removed: true,
                                    })
                                    .unwrap()
                                }
                                ("GET", "/api/v1/flows/alpha/runs") => {
                                    serde_json::to_string(&RunsListReply { runs: vec![] }).unwrap()
                                }
                                ("GET", "/api/v1/flows/alpha/models") => {
                                    serde_json::to_string(&ModelsListReply { models: vec![] })
                                        .unwrap()
                                }
                                _ => "{}".into(),
                            };
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });

        let endpoint = RemoteEndpoint::parse(&format!("http://{addr}")).unwrap();
        let base = HttpClient::new(endpoint, None).unwrap();
        assert_eq!(base.flow(), None);
        assert!(base.list_flows().await.unwrap().flows.is_empty());
        assert_eq!(base.get_flow("alpha").await.unwrap().name, "alpha");
        let rel = base.reload_flow("alpha", Some("s1"), true).await.unwrap();
        assert_eq!(rel.warning.as_deref(), Some("ok"));
        assert!(base.unregister_flow("alpha").await.unwrap().removed);

        let scoped = base.with_flow("alpha");
        assert_eq!(scoped.flow(), Some("alpha"));
        assert!(scoped.list_runs().await.unwrap().runs.is_empty());
        assert!(scoped.list_models().await.unwrap().models.is_empty());
        let scoped_reload = scoped.reload_with_session(Some("s2")).await.unwrap();
        assert_eq!(scoped_reload.warning.as_deref(), Some("ok"));

        let paths = seen.lock().unwrap().clone();
        assert!(paths.iter().any(|p| p == "GET /api/v1/flows"));
        assert!(paths.iter().any(|p| p == "GET /api/v1/flows/alpha"));
        assert!(
            paths
                .iter()
                .any(|p| p == "POST /api/v1/flows/alpha/reload?session_id=s1&recompile=true")
        );
        assert!(paths.iter().any(|p| p == "DELETE /api/v1/flows/alpha"));
        assert!(paths.iter().any(|p| p == "GET /api/v1/flows/alpha/runs"));
        assert!(paths.iter().any(|p| p == "GET /api/v1/flows/alpha/models"));
        assert!(
            paths
                .iter()
                .any(|p| p == "POST /api/v1/flows/alpha/reload?session_id=s2")
        );
        server.abort();
    }
}
