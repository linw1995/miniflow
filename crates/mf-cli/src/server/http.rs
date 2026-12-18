//! Unified Axum HTTP + WebSocket server supporting TCP and Unix Domain Sockets.

use crate::server::{
    auth::{AuthConfig, WS_TICKET_TTL, WsTicketStore},
    chat_hub::{ChatHub, ChatHubError, SessionSubscribeResult},
    observation::{ObservationBuffer, ObservationUpdate},
    workflow_hub::WorkflowHub,
};
use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, Request, State,
        rejection::JsonRejection,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, Method, StatusCode, header},
    middleware::{self, Next},
    response::IntoResponse,
    routing::{get, post},
};
use futures::{SinkExt, StreamExt};
use hyper::server::conn::http1;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use mf_protocol::{
    ErrorCode, ErrorReply, HealthReply, ObservationStream, ObservationTarget, PROTOCOL_VERSION,
    ServerMode, WsClientMessage, WsServerMessage, WsTicketReply,
    chat::{
        AgentRunPageReply, CreateSessionRequest, DisplayPageReply, MessageBodyReply,
        ModelsListReply, QueueInputReply, QueueInputRequest, RecoveryRequest, RetryTurnRequest,
        SelectModelReply, SelectModelRequest, SessionInfo, SessionListReply, SessionSnapshot,
        SteerInputReply, SteerInputRequest, SubmitTurnReply, SubmitTurnRequest,
        UpdateSessionRequest, WithdrawReply, WithdrawRequest,
    },
    encode_observation_frame,
    workflow::{RunsListReply, StartRunReply, StartRunRequest},
};
use serde::Deserialize;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, UnixListener},
    sync::{mpsc, oneshot},
    task::{JoinHandle, JoinSet},
};

const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_ACTIVE_CONNECTIONS: usize = 128;
const WS_OUTBOUND_CAPACITY: usize = 256;

#[derive(Clone)]
pub enum ServerBackend {
    Workflow(Arc<WorkflowHub>),
    Chat(Arc<ChatHub>),
}

impl ServerBackend {
    pub fn mode(&self) -> ServerMode {
        match self {
            Self::Workflow(_) => ServerMode::Workflow,
            Self::Chat(_) => ServerMode::Chat,
        }
    }

    pub fn shutdown(&self) {
        match self {
            Self::Workflow(hub) => hub.shutdown(),
            Self::Chat(hub) => hub.shutdown(),
        }
    }
}

pub struct AppState {
    pub backend: ServerBackend,
    pub auth: AuthConfig,
    pub tickets: WsTicketStore,
    /// When serving unauthenticated loopback `--web`, enforce exact Host + same-Origin checks.
    pub loopback_web_authority: Option<String>,
}

type ApiError = (StatusCode, Json<ErrorReply>);

fn api_error(status: StatusCode, code: ErrorCode, message: impl Into<String>) -> ApiError {
    (
        status,
        Json(ErrorReply {
            code,
            message: message.into(),
        }),
    )
}

fn map_chat_error(error: ChatHubError) -> ApiError {
    let (status, reply) = error.to_reply();
    (status, Json(reply))
}

fn require_auth(state: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    let value = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if state.auth.verify_bearer(value) {
        Ok(())
    } else {
        Err(api_error(
            StatusCode::UNAUTHORIZED,
            ErrorCode::Unauthorized,
            "missing or invalid bearer token",
        ))
    }
}

fn parse_body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    match body {
        Ok(Json(val)) => Ok(val),
        Err(JsonRejection::BytesRejection(_)) => Err(api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            ErrorCode::PayloadTooLarge,
            "request body exceeds limit",
        )),
        Err(error) => Err(api_error(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            format!("invalid request body: {error}"),
        )),
    }
}

fn require_workflow(state: &AppState) -> Result<Arc<WorkflowHub>, ApiError> {
    match &state.backend {
        ServerBackend::Workflow(hub) => Ok(Arc::clone(hub)),
        ServerBackend::Chat(_) => Err(api_error(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            "workflow run endpoints are only available in workflow mode",
        )),
    }
}

fn require_chat(state: &AppState) -> Result<Arc<ChatHub>, ApiError> {
    match &state.backend {
        ServerBackend::Chat(hub) => Ok(Arc::clone(hub)),
        ServerBackend::Workflow(_) => Err(api_error(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            "chat endpoints are only available in chat mode",
        )),
    }
}

pub fn build_router(state: Arc<AppState>, extra: Option<Router>) -> Router {
    let guard_authority = state.loopback_web_authority.clone();
    let api = Router::new()
        // Shared routes
        .route("/api/v1/health", get(health))
        .route("/api/v1/server", get(server_info))
        .route("/api/v1/reload", post(reload))
        .route("/api/v1/ws-ticket", post(ws_ticket))
        .route("/api/v1/ws", get(ws_upgrade))
        // Workflow routes
        .route("/api/v1/runs", get(list_runs).post(start_run))
        .route("/api/v1/runs/{run_id}", get(get_run))
        .route("/api/v1/runs/{run_id}/output", get(get_run_output))
        .route("/api/v1/runs/{run_id}/cancel", post(cancel_run))
        // Chat routes
        .route("/api/v1/sessions", get(list_sessions).post(create_session))
        .route(
            "/api/v1/sessions/{id}",
            axum::routing::patch(update_session),
        )
        .route("/api/v1/sessions/{id}/state", get(session_state))
        .route("/api/v1/sessions/{id}/messages", get(display_page))
        .route(
            "/api/v1/sessions/{id}/messages/{msg_id}/body",
            get(message_body),
        )
        .route("/api/v1/agent-runs/{run_id}", get(agent_run_page))
        .route("/api/v1/models", get(list_models))
        .route("/api/v1/models/select", post(select_model))
        .route("/api/v1/sessions/{id}/turns", post(submit_turn))
        .route(
            "/api/v1/sessions/{id}/queue",
            post(queue_input).delete(withdraw_queue),
        )
        .route(
            "/api/v1/sessions/{id}/steer",
            post(steer_input).delete(withdraw_steer),
        )
        .route("/api/v1/sessions/{id}/cancel", post(cancel_session))
        .route("/api/v1/sessions/{id}/retry", post(retry_turn))
        .route("/api/v1/sessions/{id}/recovery", post(recover_session))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state);

    let router = if let Some(extra) = extra {
        api.merge(extra)
    } else {
        api
    };
    if let Some(authority) = guard_authority {
        let origin = format!("http://{authority}");
        router.layer(middleware::from_fn(move |req: Request, next: Next| {
            let authority = authority.clone();
            let origin = origin.clone();
            async move { loopback_web_guard(req, next, &authority, &origin).await }
        }))
    } else {
        router
    }
}

async fn loopback_web_guard(
    req: Request,
    next: Next,
    authority: &str,
    expected_origin: &str,
) -> axum::response::Response {
    let host_ok = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|h| h == authority);
    if !host_ok {
        return api_error(
            StatusCode::FORBIDDEN,
            ErrorCode::Forbidden,
            "invalid Host header for loopback web server",
        )
        .into_response();
    }
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok());
    if let Some(actual) = origin
        && actual != expected_origin
    {
        return api_error(
            StatusCode::FORBIDDEN,
            ErrorCode::Forbidden,
            "cross-origin request rejected",
        )
        .into_response();
    }
    let is_mutating_api = req.uri().path().starts_with("/api/v1/")
        && !matches!(*req.method(), Method::GET | Method::HEAD);
    if is_mutating_api && origin != Some(expected_origin) {
        return api_error(
            StatusCode::FORBIDDEN,
            ErrorCode::Forbidden,
            "same-origin Origin header required",
        )
        .into_response();
    }
    next.run(req).await
}

pub async fn serve_listeners(
    app: Router,
    tcp: Option<TcpListener>,
    unix: Option<UnixListener>,
    mut shutdown: oneshot::Receiver<()>,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            accepted = accept_tcp(&tcp), if tcp.is_some() && connections.len() < MAX_ACTIVE_CONNECTIONS => {
                if let Ok(stream) = accepted {
                    let _ = stream.set_nodelay(true);
                    let service = TowerToHyperService::new(app.clone());
                    connections.spawn(async move {
                        let _ = http1::Builder::new()
                            .timer(TokioTimer::new())
                            .header_read_timeout(Duration::from_secs(15))
                            .serve_connection(TokioIo::new(stream), service)
                            .with_upgrades()
                            .await;
                    });
                }
            }
            accepted = accept_unix(&unix), if unix.is_some() && connections.len() < MAX_ACTIVE_CONNECTIONS => {
                if let Ok(stream) = accepted {
                    let service = TowerToHyperService::new(app.clone());
                    connections.spawn(async move {
                        let _ = http1::Builder::new()
                            .timer(TokioTimer::new())
                            .header_read_timeout(Duration::from_secs(15))
                            .serve_connection(TokioIo::new(stream), service)
                            .with_upgrades()
                            .await;
                    });
                }
            }
        }
    }
    connections.abort_all();
    while connections.join_next().await.is_some() {}
}

async fn accept_tcp(listener: &Option<TcpListener>) -> std::io::Result<tokio::net::TcpStream> {
    match listener {
        Some(listener) => listener.accept().await.map(|(stream, _)| stream),
        None => std::future::pending().await,
    }
}

async fn accept_unix(listener: &Option<UnixListener>) -> std::io::Result<tokio::net::UnixStream> {
    match listener {
        Some(listener) => listener.accept().await.map(|(stream, _)| stream),
        None => std::future::pending().await,
    }
}

async fn run_blocking<F, T, E>(f: F, map_err: impl FnOnce(E) -> ApiError) -> Result<T, ApiError>
where
    F: FnOnce() -> Result<T, E> + Send + 'static,
    T: Send + 'static,
    E: Send + 'static,
{
    let result = tokio::task::spawn_blocking(f).await.map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            ErrorCode::Internal,
            "server worker unavailable",
        )
    })?;
    result.map_err(map_err)
}

// --- Shared endpoints ---

async fn health(State(state): State<Arc<AppState>>) -> Json<HealthReply> {
    Json(HealthReply {
        protocol_version: PROTOCOL_VERSION,
        mode: state.backend.mode(),
    })
}

async fn server_info(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<mf_protocol::ServerInfo>, ApiError> {
    require_auth(&state, &headers)?;
    match &state.backend {
        ServerBackend::Workflow(hub) => Ok(Json(hub.server_info())),
        ServerBackend::Chat(hub) => Ok(Json(hub.server_info())),
    }
}

#[derive(Deserialize, Default)]
struct ReloadQuery {
    session_id: Option<String>,
}

async fn reload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<ReloadQuery>,
) -> Result<Json<mf_protocol::ReloadReply>, ApiError> {
    require_auth(&state, &headers)?;
    match &state.backend {
        ServerBackend::Workflow(hub) => {
            let hub = Arc::clone(hub);
            let reply = run_blocking(
                move || hub.reload(),
                |e| {
                    let (s, r) = e.to_reply();
                    (s, Json(r))
                },
            )
            .await?;
            Ok(Json(reply))
        }
        ServerBackend::Chat(hub) => {
            let hub = Arc::clone(hub);
            let session_id = query.session_id;
            let reply =
                run_blocking(move || hub.reload(session_id.as_deref()), map_chat_error).await?;
            Ok(Json(reply))
        }
    }
}

async fn ws_ticket(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<WsTicketReply>, ApiError> {
    require_auth(&state, &headers)?;
    Ok(Json(WsTicketReply {
        ticket: state.tickets.issue(),
        expires_in_secs: WS_TICKET_TTL.as_secs(),
    }))
}

// --- Workflow endpoints ---

async fn list_runs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<RunsListReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_workflow(&state)?;
    Ok(Json(RunsListReply {
        runs: hub.list_runs(),
    }))
}

async fn start_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<StartRunRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<StartRunReply>), ApiError> {
    require_auth(&state, &headers)?;
    let request = parse_body(body)?;
    let hub = require_workflow(&state)?;
    let run = run_blocking(
        move || hub.start_run(request, false),
        |e| {
            let (s, r) = e.to_reply();
            (s, Json(r))
        },
    )
    .await?;
    Ok((StatusCode::CREATED, Json(StartRunReply { run })))
}

async fn get_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
) -> Result<Json<mf_protocol::workflow::RunSummary>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_workflow(&state)?;
    hub.get_run(&run_id).map(Json).map_err(|e| {
        let (s, r) = e.to_reply();
        (s, Json(r))
    })
}

async fn get_run_output(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
) -> Result<Json<mf_protocol::workflow::RunOutputReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_workflow(&state)?;
    hub.get_run_output(&run_id).map(Json).map_err(|e| {
        let (s, r) = e.to_reply();
        (s, Json(r))
    })
}

async fn cancel_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
) -> Result<Json<mf_protocol::workflow::RunSummary>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_workflow(&state)?;
    hub.cancel_run(&run_id).map(Json).map_err(|e| {
        let (s, r) = e.to_reply();
        (s, Json(r))
    })
}

// --- Chat endpoints ---

#[derive(Deserialize)]
struct ListSessionsQuery {
    #[serde(default)]
    archived: bool,
    #[serde(default = "default_page_limit")]
    limit: usize,
    after: Option<String>,
}

fn default_page_limit() -> usize {
    50
}

async fn list_sessions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<ListSessionsQuery>,
) -> Result<Json<SessionListReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_chat(&state)?;
    let reply = run_blocking(
        move || hub.list_sessions(q.archived, q.limit, q.after),
        map_chat_error,
    )
    .await?;
    Ok(Json(reply))
}

async fn create_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<CreateSessionRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<SessionInfo>), ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_chat(&state)?;
    let session = run_blocking(move || hub.create_session(req), map_chat_error).await?;
    Ok((StatusCode::CREATED, Json(session)))
}

async fn update_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<UpdateSessionRequest>, JsonRejection>,
) -> Result<Json<SessionInfo>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_chat(&state)?;
    let session = run_blocking(move || hub.update_session(&id, req), map_chat_error).await?;
    Ok(Json(session))
}

async fn session_state(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<SessionSnapshot>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_chat(&state)?;
    let snap = run_blocking(move || hub.session_state(&id), map_chat_error).await?;
    Ok(Json(snap))
}

#[derive(Deserialize)]
struct RangeQuery {
    #[serde(default)]
    start: i64,
    #[serde(default = "default_range_end")]
    end: i64,
}

fn default_range_end() -> i64 {
    50
}

async fn display_page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<RangeQuery>,
) -> Result<Json<DisplayPageReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_chat(&state)?;
    let page = run_blocking(
        move || hub.display_page(&id, q.start, q.end),
        map_chat_error,
    )
    .await?;
    Ok(Json(page))
}

#[derive(Deserialize, Default)]
struct BodyQuery {
    argument: Option<usize>,
}

async fn message_body(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((id, msg_id)): Path<(String, String)>,
    Query(q): Query<BodyQuery>,
) -> Result<Json<MessageBodyReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_chat(&state)?;
    let reply = run_blocking(
        move || hub.message_body(&id, &msg_id, q.argument),
        map_chat_error,
    )
    .await?;
    Ok(Json(reply))
}

async fn agent_run_page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    Query(q): Query<RangeQuery>,
) -> Result<Json<AgentRunPageReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_chat(&state)?;
    let page = run_blocking(
        move || hub.agent_run_page(&run_id, q.start, q.end),
        map_chat_error,
    )
    .await?;
    Ok(Json(page))
}

async fn list_models(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<ModelsListReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_chat(&state)?;
    let models = run_blocking(move || hub.list_models(), map_chat_error).await?;
    Ok(Json(models))
}

async fn select_model(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<SelectModelRequest>, JsonRejection>,
) -> Result<Json<SelectModelReply>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_chat(&state)?;
    let reply = run_blocking(move || hub.select_model(req), map_chat_error).await?;
    Ok(Json(reply))
}

async fn submit_turn(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<SubmitTurnRequest>, JsonRejection>,
) -> Result<Json<SubmitTurnReply>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_chat(&state)?;
    let reply = run_blocking(move || hub.submit_turn(&id, req), map_chat_error).await?;
    Ok(Json(reply))
}

async fn queue_input(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<QueueInputRequest>, JsonRejection>,
) -> Result<Json<QueueInputReply>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_chat(&state)?;
    let reply = run_blocking(move || hub.queue_input(&id, req), map_chat_error).await?;
    Ok(Json(reply))
}

async fn withdraw_queue(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<WithdrawRequest>, JsonRejection>,
) -> Result<Json<WithdrawReply>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_chat(&state)?;
    let reply = run_blocking(move || hub.withdraw_queue(&id, req), map_chat_error).await?;
    Ok(Json(reply))
}

async fn steer_input(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<SteerInputRequest>, JsonRejection>,
) -> Result<Json<SteerInputReply>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_chat(&state)?;
    let reply = run_blocking(move || hub.steer_input(&id, req), map_chat_error).await?;
    Ok(Json(reply))
}

async fn withdraw_steer(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<WithdrawRequest>, JsonRejection>,
) -> Result<Json<WithdrawReply>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_chat(&state)?;
    let reply = run_blocking(move || hub.withdraw_steer(&id, req), map_chat_error).await?;
    Ok(Json(reply))
}

async fn cancel_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<SessionSnapshot>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_chat(&state)?;
    let snap = run_blocking(move || hub.cancel_session(&id), map_chat_error).await?;
    Ok(Json(snap))
}

async fn retry_turn(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<RetryTurnRequest>, JsonRejection>,
) -> Result<Json<SubmitTurnReply>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_chat(&state)?;
    let reply = run_blocking(move || hub.retry_turn(&id, req), map_chat_error).await?;
    Ok(Json(reply))
}

async fn recover_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<RecoveryRequest>, JsonRejection>,
) -> Result<Json<SessionSnapshot>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_chat(&state)?;
    let snap = run_blocking(move || hub.recover_session(&id, req), map_chat_error).await?;
    Ok(Json(snap))
}

// --- WebSocket ---

#[derive(Deserialize)]
struct WsQuery {
    ticket: Option<String>,
}

async fn ws_upgrade(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<WsQuery>,
    ws: WebSocketUpgrade,
) -> Result<impl IntoResponse, ApiError> {
    let bearer_ok = state.auth.verify_bearer(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
    );
    let ticket_ok = query
        .ticket
        .as_deref()
        .is_some_and(|ticket| state.tickets.redeem(ticket));
    if !bearer_ok && !ticket_ok {
        return Err(api_error(
            StatusCode::UNAUTHORIZED,
            ErrorCode::Unauthorized,
            "missing or invalid websocket credentials",
        ));
    }
    Ok(ws.on_upgrade(move |socket| handle_ws(socket, state)))
}

enum Outbound {
    Json(Box<WsServerMessage>),
    Binary(Vec<u8>),
}

async fn handle_ws(socket: WebSocket, state: Arc<AppState>) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Outbound>(WS_OUTBOUND_CAPACITY);

    let writer = tokio::spawn(async move {
        while let Some(item) = out_rx.recv().await {
            let message = match item {
                Outbound::Json(msg) => match serde_json::to_string(&msg) {
                    Ok(text) => Message::Text(text.into()),
                    Err(_) => continue,
                },
                Outbound::Binary(bytes) => Message::Binary(bytes.into()),
            };
            if ws_tx.send(message).await.is_err() {
                break;
            }
        }
    });

    // Forward global chat events (ModelSelected, ContextWindowUpdated, WorkflowReloaded).
    let global_task: Option<JoinHandle<()>> = match &state.backend {
        ServerBackend::Chat(hub) => {
            let mut rx = hub.subscribe_global();
            let tx = out_tx.clone();
            Some(tokio::spawn(async move {
                while let Ok(msg) = rx.recv().await {
                    if tx.send(Outbound::Json(Box::new(msg))).await.is_err() {
                        break;
                    }
                }
            }))
        }
        ServerBackend::Workflow(_) => None,
    };

    let mut runs_task: Option<JoinHandle<()>> = None;
    let mut session_tasks: BTreeMap<String, JoinHandle<()>> = BTreeMap::new();
    let mut obs_tasks: BTreeMap<ObservationTarget, JoinHandle<()>> = BTreeMap::new();
    let mut client_id = uuid::Uuid::new_v4().to_string();

    while let Some(Ok(frame)) = ws_rx.next().await {
        match frame {
            Message::Text(text) => {
                let Ok(command) = serde_json::from_str::<WsClientMessage>(&text) else {
                    let _ = send_json(
                        &out_tx,
                        WsServerMessage::Error(ErrorReply {
                            code: ErrorCode::BadRequest,
                            message: "invalid websocket command".into(),
                        }),
                    )
                    .await;
                    continue;
                };
                match command {
                    WsClientMessage::Hello {
                        client_id: provided,
                        protocol_version,
                    } => {
                        if protocol_version != PROTOCOL_VERSION {
                            let _ = send_json(
                                &out_tx,
                                WsServerMessage::Error(ErrorReply {
                                    code: ErrorCode::BadRequest,
                                    message: format!(
                                        "unsupported protocol version {protocol_version} (server uses {PROTOCOL_VERSION})"
                                    ),
                                }),
                            )
                            .await;
                            break;
                        }
                        if !provided.trim().is_empty() {
                            client_id = provided;
                        }
                        let _ = send_json(
                            &out_tx,
                            WsServerMessage::Welcome {
                                protocol_version: PROTOCOL_VERSION,
                                mode: state.backend.mode(),
                                client_id: client_id.clone(),
                            },
                        )
                        .await;
                    }
                    WsClientMessage::Ping { nonce } => {
                        let _ = send_json(&out_tx, WsServerMessage::Pong { nonce }).await;
                    }
                    WsClientMessage::SubscribeRuns => match &state.backend {
                        ServerBackend::Workflow(hub) => {
                            if let Some(old) = runs_task.take() {
                                old.abort();
                            }
                            let mut rx = hub.subscribe_events();
                            let runs = hub.list_runs();
                            if send_json(&out_tx, WsServerMessage::RunsSnapshot { runs })
                                .await
                                .is_err()
                            {
                                break;
                            }
                            let tx = out_tx.clone();
                            runs_task = Some(tokio::spawn(async move {
                                while let Ok(event) = rx.recv().await {
                                    if tx.send(Outbound::Json(Box::new(event))).await.is_err() {
                                        break;
                                    }
                                }
                            }));
                        }
                        ServerBackend::Chat(_) => {
                            let _ = send_json(
                                &out_tx,
                                WsServerMessage::Error(ErrorReply {
                                    code: ErrorCode::BadRequest,
                                    message: "runs subscription requires workflow mode".into(),
                                }),
                            )
                            .await;
                        }
                    },
                    WsClientMessage::UnsubscribeRuns => {
                        if let Some(old) = runs_task.take() {
                            old.abort();
                        }
                    }
                    WsClientMessage::SubscribeSession {
                        session_id,
                        after_seq,
                    } => match &state.backend {
                        ServerBackend::Chat(hub) => {
                            if let Some(old) = session_tasks.remove(&session_id) {
                                old.abort();
                            }
                            match hub.subscribe_session(&session_id, after_seq) {
                                Ok((initial, mut rx)) => {
                                    let mut max_sent = after_seq.unwrap_or(0);
                                    match initial {
                                        SessionSubscribeResult::Snapshot(snapshot) => {
                                            max_sent = snapshot.event_seq;
                                            if send_json(
                                                &out_tx,
                                                WsServerMessage::SessionSnapshot { snapshot },
                                            )
                                            .await
                                            .is_err()
                                            {
                                                break;
                                            }
                                        }
                                        SessionSubscribeResult::Events(events) => {
                                            for envelope in events {
                                                max_sent = max_sent.max(envelope.seq);
                                                if send_json(
                                                    &out_tx,
                                                    WsServerMessage::SessionEvent {
                                                        envelope: Box::new(envelope),
                                                    },
                                                )
                                                .await
                                                .is_err()
                                                {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    let tx = out_tx.clone();
                                    let task = tokio::spawn(async move {
                                        loop {
                                            match rx.recv().await {
                                                Ok(envelope) => {
                                                    if envelope.seq <= max_sent {
                                                        continue;
                                                    }
                                                    max_sent = envelope.seq;
                                                    if tx
                                                        .send(Outbound::Json(Box::new(
                                                            WsServerMessage::SessionEvent {
                                                                envelope: Box::new(envelope),
                                                            },
                                                        )))
                                                        .await
                                                        .is_err()
                                                    {
                                                        break;
                                                    }
                                                }
                                                Err(tokio::sync::broadcast::error::RecvError::Lagged(
                                                    _,
                                                )) => {
                                                    let _ = send_json(
                                                        &tx,
                                                        WsServerMessage::Error(ErrorReply {
                                                            code: ErrorCode::Stale,
                                                            message:
                                                                "session stream lagged; resubscribe"
                                                                    .into(),
                                                        }),
                                                    )
                                                    .await;
                                                    break;
                                                }
                                                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                                    break
                                                }
                                            }
                                        }
                                    });
                                    session_tasks.insert(session_id, task);
                                }
                                Err(error) => {
                                    let (_, reply) = error.to_reply();
                                    let _ = send_json(&out_tx, WsServerMessage::Error(reply)).await;
                                }
                            }
                        }
                        ServerBackend::Workflow(_) => {
                            let _ = send_json(
                                &out_tx,
                                WsServerMessage::Error(ErrorReply {
                                    code: ErrorCode::BadRequest,
                                    message: "session subscription requires chat mode".into(),
                                }),
                            )
                            .await;
                        }
                    },
                    WsClientMessage::UnsubscribeSession { session_id } => {
                        if let Some(old) = session_tasks.remove(&session_id) {
                            old.abort();
                        }
                    }
                    WsClientMessage::AckReturned {
                        session_id,
                        returned_id,
                    } => {
                        if let ServerBackend::Chat(hub) = &state.backend {
                            hub.ack_returned(&session_id, returned_id);
                        }
                    }
                    WsClientMessage::SubscribeObservation {
                        target,
                        enabled,
                        after_seq,
                    } => {
                        if let Some(old) = obs_tasks.remove(&target) {
                            old.abort();
                        }
                        if !enabled {
                            continue;
                        }
                        match (&state.backend, &target) {
                            (ServerBackend::Workflow(hub), ObservationTarget::Run { run_id }) => {
                                let Some(buffer) = hub.observation_buffer(run_id) else {
                                    let _ = send_json(
                                        &out_tx,
                                        WsServerMessage::Error(ErrorReply {
                                            code: ErrorCode::NotFound,
                                            message: "observation target not found".into(),
                                        }),
                                    )
                                    .await;
                                    continue;
                                };
                                let handle = spawn_observation_forwarder(
                                    target.clone(),
                                    buffer,
                                    after_seq,
                                    out_tx.clone(),
                                );
                                obs_tasks.insert(target, handle);
                            }
                            (
                                ServerBackend::Chat(hub),
                                ObservationTarget::Session { session_id },
                            ) => {
                                let (initial, mut obs_rx) =
                                    hub.subscribe_session_observation(session_id);
                                let target_clone = target.clone();
                                let tx_clone = out_tx.clone();
                                let handle = tokio::spawn(async move {
                                    let mut current_task = initial.map(|buf| {
                                        spawn_observation_forwarder(
                                            target_clone.clone(),
                                            buf,
                                            after_seq,
                                            tx_clone.clone(),
                                        )
                                    });
                                    while let Ok(next_buf) = obs_rx.recv().await {
                                        if let Some(old) = current_task.take() {
                                            old.abort();
                                        }
                                        current_task = Some(spawn_observation_forwarder(
                                            target_clone.clone(),
                                            next_buf,
                                            None,
                                            tx_clone.clone(),
                                        ));
                                    }
                                    if let Some(old) = current_task.take() {
                                        old.abort();
                                    }
                                });
                                obs_tasks.insert(target, handle);
                            }
                            _ => {
                                let _ = send_json(
                                    &out_tx,
                                    WsServerMessage::Error(ErrorReply {
                                        code: ErrorCode::BadRequest,
                                        message: "observation target does not match server mode"
                                            .into(),
                                    }),
                                )
                                .await;
                            }
                        }
                    }
                }
            }
            Message::Close(_) => break,
            Message::Ping(_) | Message::Pong(_) | Message::Binary(_) => {}
        }
    }

    if let Some(task) = global_task {
        task.abort();
    }
    if let Some(task) = runs_task {
        task.abort();
    }
    for task in session_tasks.into_values() {
        task.abort();
    }
    for task in obs_tasks.into_values() {
        task.abort();
    }
    drop(out_tx);
    let _ = writer.await;
}

fn spawn_observation_forwarder(
    target: ObservationTarget,
    buffer: ObservationBuffer,
    after_seq: Option<u64>,
    out_tx: mpsc::Sender<Outbound>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let (replay, mut rx) = buffer.replay_and_subscribe(after_seq);
        let run_id = replay.info.run_id.clone();
        let last_replayed = replay
            .frames
            .last()
            .map(|f| f.obs_seq)
            .or(after_seq)
            .unwrap_or(0);

        if send_json(
            &out_tx,
            WsServerMessage::ObservationStarted {
                target: target.clone(),
                run: replay.info,
                description: Some(replay.description),
            },
        )
        .await
        .is_err()
        {
            return;
        }
        if !replay.stderr.is_empty()
            && send_json(
                &out_tx,
                WsServerMessage::ObservationOutput {
                    target: target.clone(),
                    run_id: run_id.clone(),
                    stream: ObservationStream::Stderr,
                    text: replay.stderr,
                },
            )
            .await
            .is_err()
        {
            return;
        }
        for frame in replay.frames {
            if let Ok(encoded) = encode_observation_frame(&frame)
                && out_tx.send(Outbound::Binary(encoded)).await.is_err()
            {
                return;
            }
        }
        if let Some(finished) = replay.finished {
            let _ = send_json(
                &out_tx,
                WsServerMessage::ObservationFinished {
                    target,
                    run_id,
                    exit_code: finished.exit_code,
                    signal: finished.signal,
                    elapsed_ms: finished.elapsed_ms,
                    capture_error: finished.capture_error,
                },
            )
            .await;
            return;
        }

        let mut max_sent = last_replayed;
        loop {
            match rx.recv().await {
                Ok(ObservationUpdate::Frame(frame)) => {
                    if frame.obs_seq <= max_sent {
                        continue;
                    }
                    max_sent = frame.obs_seq;
                    if let Ok(encoded) = encode_observation_frame(&frame)
                        && out_tx.try_send(Outbound::Binary(encoded)).is_err()
                    {
                        break;
                    }
                }
                Ok(ObservationUpdate::Output {
                    target,
                    run_id,
                    stream,
                    text,
                }) => {
                    if send_json(
                        &out_tx,
                        WsServerMessage::ObservationOutput {
                            target,
                            run_id,
                            stream,
                            text,
                        },
                    )
                    .await
                    .is_err()
                    {
                        break;
                    }
                }
                Ok(ObservationUpdate::Finished {
                    target,
                    run_id,
                    exit_code,
                    signal,
                    elapsed_ms,
                    capture_error,
                }) => {
                    let _ = send_json(
                        &out_tx,
                        WsServerMessage::ObservationFinished {
                            target,
                            run_id,
                            exit_code,
                            signal,
                            elapsed_ms,
                            capture_error,
                        },
                    )
                    .await;
                    break;
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let _ = send_json(
                        &out_tx,
                        WsServerMessage::Error(ErrorReply {
                            code: ErrorCode::Stale,
                            message: "observation stream lagged; resubscribe to resync".into(),
                        }),
                    )
                    .await;
                    break;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

async fn send_json(tx: &mpsc::Sender<Outbound>, message: WsServerMessage) -> Result<(), ()> {
    tx.send(Outbound::Json(Box::new(message)))
        .await
        .map_err(|_| ())
}
