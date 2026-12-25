//! Unified Axum HTTP + WebSocket server supporting TCP and Unix Domain Sockets.

use crate::server::{
    auth::{AuthConfig, WS_TICKET_TTL, WsTicketStore},
    chat_hub::{ChatHub, ChatHubError, SessionSubscribeResult},
    multi_flow_hub::{MultiFlowHub, MultiFlowHubError},
    observation::{ObservationBuffer, ObservationUpdate},
    observation_store::{LogQuery, SpanQuery},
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
        AgentRunPageReply, CreateSessionRequest, DeleteSessionReply, DisplayPageReply,
        ModelsListReply, QueueInputReply, QueueInputRequest, RecoveryRequest,
        RespondToolConfirmationReply, RespondToolConfirmationRequest, RetryTurnRequest,
        SelectModelReply, SelectModelRequest, SessionInfo, SessionListReply, SessionSnapshot,
        SteerInputReply, SteerInputRequest, SubmitTurnReply, SubmitTurnRequest,
        UpdateSessionRequest, WithdrawReply, WithdrawRequest,
    },
    encode_observation_frame,
    flows::{
        CompileFlowRequest, FlowInfo, FlowReloadReply, FlowsListReply, RegisterFlowRequest,
        UnregisterFlowReply,
    },
    schedules::{
        CreateScheduleRequest, DeleteScheduleReply, ScheduleInfo, ScheduleListReply,
        UpdateScheduleRequest,
    },
    workflow::{RunLogsReply, RunSpansReply, RunsListReply, StartRunReply, StartRunRequest},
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
pub struct ServerBackend(Arc<MultiFlowHub>);

impl ServerBackend {
    pub fn workflow(hub: Arc<WorkflowHub>) -> Self {
        Self(MultiFlowHub::single_workflow(hub))
    }

    pub fn chat(hub: Arc<ChatHub>) -> Self {
        Self(MultiFlowHub::single_chat(hub))
    }

    pub fn multi_flow(hub: Arc<MultiFlowHub>) -> Self {
        Self(hub)
    }

    pub fn hub(&self) -> &Arc<MultiFlowHub> {
        &self.0
    }

    pub fn mode(&self) -> ServerMode {
        self.0.mode()
    }

    pub fn shutdown(&self) {
        self.0.shutdown();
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

fn map_multi_flow_error(error: MultiFlowHubError) -> ApiError {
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

fn require_single_workflow(state: &AppState) -> Result<Arc<WorkflowHub>, ApiError> {
    state.backend.hub().primary_workflow_hub().ok_or_else(|| {
        api_error(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            "workflow run endpoints are only available in workflow mode",
        )
    })
}

fn require_workflow_or_multi(state: &AppState) -> Result<Arc<MultiFlowHub>, ApiError> {
    match state.backend.mode() {
        ServerMode::Workflow | ServerMode::MultiFlow => Ok(Arc::clone(state.backend.hub())),
        ServerMode::Chat => Err(api_error(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            "workflow run endpoints are only available in workflow or multi-flow mode",
        )),
    }
}

fn require_chat(state: &AppState) -> Result<Arc<ChatHub>, ApiError> {
    state.backend.hub().primary_chat_hub().ok_or_else(|| {
        api_error(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            "chat endpoints are only available in chat mode",
        )
    })
}

fn require_flow_workflow(state: &AppState, flow: &str) -> Result<Arc<WorkflowHub>, ApiError> {
    state
        .backend
        .hub()
        .workflow_hub(flow)
        .map_err(map_multi_flow_error)
}

fn require_flow_chat(state: &AppState, flow: &str) -> Result<Arc<ChatHub>, ApiError> {
    state
        .backend
        .hub()
        .chat_hub(flow)
        .map_err(map_multi_flow_error)
}

fn require_chat_for_session(state: &AppState, session_id: &str) -> Result<Arc<ChatHub>, ApiError> {
    match state.backend.mode() {
        ServerMode::Chat => require_chat(state),
        ServerMode::MultiFlow => state
            .backend
            .hub()
            .find_chat_hub_for_session(session_id)
            .map_err(map_multi_flow_error),
        ServerMode::Workflow => Err(api_error(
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
        // Multi-flow registry routes
        .route("/api/v1/flows", get(list_flows).post(register_flow))
        .route("/api/v1/flows/compile", post(compile_flow))
        .route(
            "/api/v1/flows/{flow}",
            get(get_flow).delete(unregister_flow),
        )
        .route("/api/v1/flows/{flow}/reload", post(reload_flow))
        // Flow-scoped workflow routes
        .route(
            "/api/v1/flows/{flow}/runs",
            get(list_flow_runs).post(start_flow_run),
        )
        .route("/api/v1/flows/{flow}/runs/{run_id}", get(get_flow_run))
        .route(
            "/api/v1/flows/{flow}/runs/{run_id}/output",
            get(get_flow_run_output),
        )
        .route(
            "/api/v1/flows/{flow}/runs/{run_id}/spans",
            get(get_flow_run_spans),
        )
        .route(
            "/api/v1/flows/{flow}/runs/{run_id}/logs",
            get(get_flow_run_logs),
        )
        .route(
            "/api/v1/flows/{flow}/runs/{run_id}/cancel",
            post(cancel_flow_run),
        )
        // Flow-scoped chat routes
        .route(
            "/api/v1/flows/{flow}/sessions",
            get(list_flow_sessions).post(create_flow_session),
        )
        .route(
            "/api/v1/flows/{flow}/sessions/{id}",
            axum::routing::patch(update_flow_session).delete(delete_flow_session),
        )
        .route(
            "/api/v1/flows/{flow}/sessions/{id}/state",
            get(flow_session_state),
        )
        .route(
            "/api/v1/flows/{flow}/sessions/{id}/messages",
            get(flow_display_page),
        )
        .route(
            "/api/v1/flows/{flow}/agent-runs/{run_id}",
            get(flow_agent_run_page),
        )
        .route("/api/v1/flows/{flow}/models", get(list_flow_models))
        .route(
            "/api/v1/flows/{flow}/models/select",
            post(select_flow_model),
        )
        .route(
            "/api/v1/flows/{flow}/sessions/{id}/turns",
            post(submit_flow_turn),
        )
        .route(
            "/api/v1/flows/{flow}/sessions/{id}/queue",
            post(queue_flow_input).delete(withdraw_flow_queue),
        )
        .route(
            "/api/v1/flows/{flow}/sessions/{id}/steer",
            post(steer_flow_input).delete(withdraw_flow_steer),
        )
        .route(
            "/api/v1/flows/{flow}/sessions/{id}/confirmations/{confirmation_id}",
            post(respond_flow_tool_confirmation),
        )
        .route(
            "/api/v1/flows/{flow}/sessions/{id}/cancel",
            post(cancel_flow_session),
        )
        .route(
            "/api/v1/flows/{flow}/sessions/{id}/retry",
            post(retry_flow_turn),
        )
        .route(
            "/api/v1/flows/{flow}/sessions/{id}/recovery",
            post(recover_flow_session),
        )
        // Flow-scoped schedule routes
        .route(
            "/api/v1/flows/{flow}/schedules",
            get(list_flow_schedules).post(create_flow_schedule),
        )
        .route(
            "/api/v1/flows/{flow}/schedules/{id}",
            get(get_flow_schedule)
                .patch(update_flow_schedule)
                .delete(delete_flow_schedule),
        )
        // Top-level schedule routes
        .route(
            "/api/v1/schedules",
            get(list_schedules).post(create_schedule),
        )
        .route(
            "/api/v1/schedules/{id}",
            get(get_schedule)
                .patch(update_schedule)
                .delete(delete_schedule),
        )
        // Top-level workflow routes (single-flow & aggregated multi-flow)
        .route("/api/v1/runs", get(list_runs).post(start_run))
        .route("/api/v1/runs/{run_id}", get(get_run))
        .route("/api/v1/runs/{run_id}/output", get(get_run_output))
        .route("/api/v1/runs/{run_id}/spans", get(get_run_spans))
        .route("/api/v1/runs/{run_id}/logs", get(get_run_logs))
        .route("/api/v1/runs/{run_id}/cancel", post(cancel_run))
        // Top-level chat routes (single-flow compatibility & session-by-id lookup)
        .route("/api/v1/sessions", get(list_sessions).post(create_session))
        .route(
            "/api/v1/sessions/{id}",
            axum::routing::patch(update_session).delete(delete_session),
        )
        .route("/api/v1/sessions/{id}/state", get(session_state))
        .route("/api/v1/sessions/{id}/messages", get(display_page))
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
        .route(
            "/api/v1/sessions/{id}/confirmations/{confirmation_id}",
            post(respond_tool_confirmation),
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
    Ok(Json(state.backend.hub().server_info()))
}

#[derive(Deserialize, Default)]
struct ReloadQuery {
    session_id: Option<String>,
    #[serde(default)]
    recompile: bool,
}

async fn reload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<ReloadQuery>,
) -> Result<Json<mf_protocol::ReloadReply>, ApiError> {
    require_auth(&state, &headers)?;
    match state.backend.mode() {
        ServerMode::Workflow => {
            let hub = require_single_workflow(&state)?;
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
        ServerMode::Chat => {
            let hub = require_chat(&state)?;
            let session_id = query.session_id;
            let reply =
                run_blocking(move || hub.reload(session_id.as_deref()), map_chat_error).await?;
            Ok(Json(reply))
        }
        ServerMode::MultiFlow => Err(api_error(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            "use POST /api/v1/flows/{flow}/reload in multi-flow mode",
        )),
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

// --- Multi-flow registry endpoints ---

async fn list_flows(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<FlowsListReply>, ApiError> {
    require_auth(&state, &headers)?;
    Ok(Json(FlowsListReply {
        flows: state.backend.hub().list_flows(),
    }))
}

async fn get_flow(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(flow): Path<String>,
) -> Result<Json<FlowInfo>, ApiError> {
    require_auth(&state, &headers)?;
    state
        .backend
        .hub()
        .get_flow(&flow)
        .map(Json)
        .map_err(map_multi_flow_error)
}

async fn register_flow(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<RegisterFlowRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<FlowInfo>), ApiError> {
    require_auth(&state, &headers)?;
    let request = parse_body(body)?;
    let hub = Arc::clone(state.backend.hub());
    let info = run_blocking(move || hub.register_flow(request), map_multi_flow_error).await?;
    Ok((StatusCode::CREATED, Json(info)))
}

async fn compile_flow(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<CompileFlowRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<FlowInfo>), ApiError> {
    require_auth(&state, &headers)?;
    let request = parse_body(body)?;
    let hub = Arc::clone(state.backend.hub());
    let info = run_blocking(
        move || hub.compile_and_register_flow(request),
        map_multi_flow_error,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(info)))
}

async fn unregister_flow(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(flow): Path<String>,
) -> Result<Json<UnregisterFlowReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = Arc::clone(state.backend.hub());
    let reply = run_blocking(move || hub.unregister_flow(&flow), map_multi_flow_error).await?;
    Ok(Json(reply))
}

async fn reload_flow(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(flow): Path<String>,
    Query(query): Query<ReloadQuery>,
) -> Result<Json<FlowReloadReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = Arc::clone(state.backend.hub());
    let session_id = query.session_id;
    let recompile = query.recompile;
    let reply = run_blocking(
        move || hub.reload_flow(&flow, session_id.as_deref(), recompile),
        map_multi_flow_error,
    )
    .await?;
    Ok(Json(reply))
}

// --- Flow-scoped workflow endpoints ---

async fn list_flow_runs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(flow): Path<String>,
) -> Result<Json<RunsListReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_flow_workflow(&state, &flow)?;
    Ok(Json(RunsListReply {
        runs: hub.list_runs(),
    }))
}

async fn start_flow_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(flow): Path<String>,
    body: Result<Json<StartRunRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<StartRunReply>), ApiError> {
    require_auth(&state, &headers)?;
    let request = parse_body(body)?;
    let hub = Arc::clone(state.backend.hub());
    let run = run_blocking(
        move || hub.start_flow_run(&flow, request),
        map_multi_flow_error,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(StartRunReply { run })))
}

async fn get_flow_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, run_id)): Path<(String, String)>,
) -> Result<Json<mf_protocol::workflow::RunSummary>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_flow_workflow(&state, &flow)?;
    hub.get_run(&run_id).map(Json).map_err(|e| {
        let (s, r) = e.to_reply();
        (s, Json(r))
    })
}

async fn get_flow_run_output(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, run_id)): Path<(String, String)>,
) -> Result<Json<mf_protocol::workflow::RunOutputReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_flow_workflow(&state, &flow)?;
    hub.get_run_output(&run_id).map(Json).map_err(|e| {
        let (s, r) = e.to_reply();
        (s, Json(r))
    })
}

#[derive(Deserialize)]
struct SpansQuery {
    name: Option<String>,
    trace_id: Option<String>,
    span_id: Option<String>,
    parent_span_id: Option<String>,
    status: Option<String>,
    status_code: Option<i32>,
    node_id: Option<String>,
    min_duration_ns: Option<i64>,
    contains: Option<String>,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_trace_limit")]
    limit: usize,
}

#[derive(Deserialize)]
struct LogsQuery {
    scope: Option<String>,
    event_name: Option<String>,
    severity: Option<String>,
    severity_min: Option<i32>,
    trace_id: Option<String>,
    span_id: Option<String>,
    node_id: Option<String>,
    contains: Option<String>,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_trace_limit")]
    limit: usize,
}

fn default_trace_limit() -> usize {
    200
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|s| !s.is_empty())
}

fn parse_span_status(raw: &str) -> Result<i32, ApiError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "unset" => Ok(0),
        "ok" => Ok(1),
        "error" => Ok(2),
        _ => Err(api_error(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            format!("invalid span status `{raw}`; expected one of: unset, ok, error"),
        )),
    }
}

fn parse_log_severity(raw: &str) -> Result<i32, ApiError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "trace" => Ok(1),
        "debug" => Ok(5),
        "info" => Ok(9),
        "warn" | "warning" => Ok(13),
        "error" => Ok(17),
        "fatal" => Ok(21),
        _ => Err(api_error(
            StatusCode::BAD_REQUEST,
            ErrorCode::BadRequest,
            format!(
                "invalid log severity `{raw}`; expected one of: trace, debug, info, warn, error, fatal"
            ),
        )),
    }
}

impl SpansQuery {
    fn into_filter(self) -> Result<SpanQuery, ApiError> {
        let parsed_status = non_empty(self.status)
            .as_deref()
            .map(parse_span_status)
            .transpose()?;
        if let Some(code) = self.status_code
            && !(0..=2).contains(&code)
        {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
                format!("invalid status_code `{code}`; expected 0 (unset), 1 (ok), or 2 (error)"),
            ));
        }
        let status_code = match (parsed_status, self.status_code) {
            (Some(a), Some(b)) if a != b => {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    ErrorCode::BadRequest,
                    "conflicting `status` and `status_code` query parameters",
                ));
            }
            (Some(a), _) => Some(a),
            (None, b) => b,
        };
        if let Some(min_dur) = self.min_duration_ns
            && min_dur < 0
        {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
                "`min_duration_ns` must be nonnegative",
            ));
        }
        Ok(SpanQuery {
            name: non_empty(self.name),
            trace_id: non_empty(self.trace_id),
            span_id: non_empty(self.span_id),
            parent_span_id: non_empty(self.parent_span_id),
            status_code,
            node_id: non_empty(self.node_id),
            min_duration_ns: self.min_duration_ns,
            contains: non_empty(self.contains),
            offset: self.offset,
            limit: self.limit.clamp(1, 2_000),
        })
    }
}

impl LogsQuery {
    fn into_filter(self) -> Result<LogQuery, ApiError> {
        let parsed_severity = non_empty(self.severity)
            .as_deref()
            .map(parse_log_severity)
            .transpose()?;
        if let Some(sev) = self.severity_min
            && !(0..=24).contains(&sev)
        {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                ErrorCode::BadRequest,
                format!("invalid severity_min `{sev}`; expected an integer from 0 to 24"),
            ));
        }
        let severity_min = match (parsed_severity, self.severity_min) {
            (Some(a), Some(b)) if a != b => {
                return Err(api_error(
                    StatusCode::BAD_REQUEST,
                    ErrorCode::BadRequest,
                    "conflicting `severity` and `severity_min` query parameters",
                ));
            }
            (Some(a), _) => Some(a),
            (None, b) => b,
        };
        Ok(LogQuery {
            scope: non_empty(self.scope),
            event_name: non_empty(self.event_name),
            severity_min,
            trace_id: non_empty(self.trace_id),
            span_id: non_empty(self.span_id),
            node_id: non_empty(self.node_id),
            contains: non_empty(self.contains),
            offset: self.offset,
            limit: self.limit.clamp(1, 2_000),
        })
    }
}

async fn get_flow_run_spans(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, run_id)): Path<(String, String)>,
    Query(query): Query<SpansQuery>,
) -> Result<Json<RunSpansReply>, ApiError> {
    require_auth(&state, &headers)?;
    let filter = query.into_filter()?;
    let hub = Arc::clone(state.backend.hub());
    let reply = run_blocking(
        move || hub.query_run_spans(&run_id, Some(&flow), &filter),
        map_multi_flow_error,
    )
    .await?;
    Ok(Json(reply))
}

async fn get_flow_run_logs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, run_id)): Path<(String, String)>,
    Query(query): Query<LogsQuery>,
) -> Result<Json<RunLogsReply>, ApiError> {
    require_auth(&state, &headers)?;
    let filter = query.into_filter()?;
    let hub = Arc::clone(state.backend.hub());
    let reply = run_blocking(
        move || hub.query_run_logs(&run_id, Some(&flow), &filter),
        map_multi_flow_error,
    )
    .await?;
    Ok(Json(reply))
}

async fn cancel_flow_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, run_id)): Path<(String, String)>,
) -> Result<Json<mf_protocol::workflow::RunSummary>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_flow_workflow(&state, &flow)?;
    hub.cancel_run(&run_id).map(Json).map_err(|e| {
        let (s, r) = e.to_reply();
        (s, Json(r))
    })
}

// --- Schedule endpoints ---

#[derive(Deserialize, Default)]
struct ScheduleListQuery {
    enabled: Option<bool>,
}

async fn list_flow_schedules(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(flow): Path<String>,
    Query(query): Query<ScheduleListQuery>,
) -> Result<Json<ScheduleListReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = Arc::clone(state.backend.hub());
    let reply = run_blocking(
        move || hub.list_schedules(Some(&flow), query.enabled),
        map_multi_flow_error,
    )
    .await?;
    Ok(Json(reply))
}

async fn create_flow_schedule(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(flow): Path<String>,
    body: Result<Json<CreateScheduleRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ScheduleInfo>), ApiError> {
    require_auth(&state, &headers)?;
    let request = parse_body(body)?;
    let hub = Arc::clone(state.backend.hub());
    let info = run_blocking(
        move || hub.create_schedule(Some(&flow), request),
        map_multi_flow_error,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(info)))
}

async fn get_flow_schedule(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, id)): Path<(String, String)>,
) -> Result<Json<ScheduleInfo>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = Arc::clone(state.backend.hub());
    let info = run_blocking(
        move || hub.get_schedule(Some(&flow), &id),
        map_multi_flow_error,
    )
    .await?;
    Ok(Json(info))
}

async fn update_flow_schedule(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, id)): Path<(String, String)>,
    body: Result<Json<UpdateScheduleRequest>, JsonRejection>,
) -> Result<Json<ScheduleInfo>, ApiError> {
    require_auth(&state, &headers)?;
    let request = parse_body(body)?;
    let hub = Arc::clone(state.backend.hub());
    let info = run_blocking(
        move || hub.update_schedule(Some(&flow), &id, request),
        map_multi_flow_error,
    )
    .await?;
    Ok(Json(info))
}

async fn delete_flow_schedule(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, id)): Path<(String, String)>,
) -> Result<Json<DeleteScheduleReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = Arc::clone(state.backend.hub());
    let reply = run_blocking(
        move || hub.delete_schedule(Some(&flow), &id),
        map_multi_flow_error,
    )
    .await?;
    Ok(Json(reply))
}

async fn list_schedules(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<ScheduleListQuery>,
) -> Result<Json<ScheduleListReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = Arc::clone(state.backend.hub());
    let reply = run_blocking(
        move || hub.list_schedules(None, query.enabled),
        map_multi_flow_error,
    )
    .await?;
    Ok(Json(reply))
}

async fn create_schedule(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<CreateScheduleRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ScheduleInfo>), ApiError> {
    require_auth(&state, &headers)?;
    let request = parse_body(body)?;
    let hub = Arc::clone(state.backend.hub());
    let info = run_blocking(
        move || hub.create_schedule(None, request),
        map_multi_flow_error,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(info)))
}

async fn get_schedule(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<ScheduleInfo>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = Arc::clone(state.backend.hub());
    let info = run_blocking(move || hub.get_schedule(None, &id), map_multi_flow_error).await?;
    Ok(Json(info))
}

async fn update_schedule(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<UpdateScheduleRequest>, JsonRejection>,
) -> Result<Json<ScheduleInfo>, ApiError> {
    require_auth(&state, &headers)?;
    let request = parse_body(body)?;
    let hub = Arc::clone(state.backend.hub());
    let info = run_blocking(
        move || hub.update_schedule(None, &id, request),
        map_multi_flow_error,
    )
    .await?;
    Ok(Json(info))
}

async fn delete_schedule(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<DeleteScheduleReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = Arc::clone(state.backend.hub());
    let reply = run_blocking(move || hub.delete_schedule(None, &id), map_multi_flow_error).await?;
    Ok(Json(reply))
}

// --- Workflow endpoints ---

async fn list_runs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<RunsListReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_workflow_or_multi(&state)?;
    Ok(Json(RunsListReply {
        runs: hub.list_all_runs(),
    }))
}

async fn start_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<StartRunRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<StartRunReply>), ApiError> {
    require_auth(&state, &headers)?;
    let mut request = parse_body(body)?;
    let multi = require_workflow_or_multi(&state)?;
    let flow = request.flow.take();
    let hub = multi
        .resolve_workflow_for_start(flow.as_deref())
        .map_err(map_multi_flow_error)?;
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
    let multi = require_workflow_or_multi(&state)?;
    multi
        .get_run(&run_id)
        .map(Json)
        .map_err(map_multi_flow_error)
}

async fn get_run_output(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
) -> Result<Json<mf_protocol::workflow::RunOutputReply>, ApiError> {
    require_auth(&state, &headers)?;
    let multi = require_workflow_or_multi(&state)?;
    multi
        .get_run_output(&run_id)
        .map(Json)
        .map_err(map_multi_flow_error)
}

async fn get_run_spans(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    Query(query): Query<SpansQuery>,
) -> Result<Json<RunSpansReply>, ApiError> {
    require_auth(&state, &headers)?;
    let multi = require_workflow_or_multi(&state)?;
    let filter = query.into_filter()?;
    let reply = run_blocking(
        move || multi.query_run_spans(&run_id, None, &filter),
        map_multi_flow_error,
    )
    .await?;
    Ok(Json(reply))
}

async fn get_run_logs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    Query(query): Query<LogsQuery>,
) -> Result<Json<RunLogsReply>, ApiError> {
    require_auth(&state, &headers)?;
    let multi = require_workflow_or_multi(&state)?;
    let filter = query.into_filter()?;
    let reply = run_blocking(
        move || multi.query_run_logs(&run_id, None, &filter),
        map_multi_flow_error,
    )
    .await?;
    Ok(Json(reply))
}

async fn cancel_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
) -> Result<Json<mf_protocol::workflow::RunSummary>, ApiError> {
    require_auth(&state, &headers)?;
    let multi = require_workflow_or_multi(&state)?;
    let hub = multi
        .find_workflow_hub_for_run(&run_id)
        .map_err(map_multi_flow_error)?;
    hub.cancel_run(&run_id).map(Json).map_err(|e| {
        let (s, r) = e.to_reply();
        (s, Json(r))
    })
}

// --- Flow-scoped chat endpoints ---

async fn list_flow_sessions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(flow): Path<String>,
    Query(q): Query<ListSessionsQuery>,
) -> Result<Json<SessionListReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_flow_chat(&state, &flow)?;
    let reply = run_blocking(
        move || hub.list_sessions(q.archived, q.limit, q.after),
        map_chat_error,
    )
    .await?;
    Ok(Json(reply))
}

async fn create_flow_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(flow): Path<String>,
    body: Result<Json<CreateSessionRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<SessionInfo>), ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_flow_chat(&state, &flow)?;
    let session = run_blocking(move || hub.create_session(req), map_chat_error).await?;
    Ok((StatusCode::CREATED, Json(session)))
}

async fn update_flow_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, id)): Path<(String, String)>,
    body: Result<Json<UpdateSessionRequest>, JsonRejection>,
) -> Result<Json<SessionInfo>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_flow_chat(&state, &flow)?;
    let session = run_blocking(move || hub.update_session(&id, req), map_chat_error).await?;
    Ok(Json(session))
}

async fn delete_flow_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, id)): Path<(String, String)>,
) -> Result<Json<DeleteSessionReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_flow_chat(&state, &flow)?;
    let reply = run_blocking(move || hub.delete_session(&id), map_chat_error).await?;
    Ok(Json(reply))
}

async fn flow_session_state(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, id)): Path<(String, String)>,
) -> Result<Json<SessionSnapshot>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_flow_chat(&state, &flow)?;
    let snap = run_blocking(move || hub.session_state(&id), map_chat_error).await?;
    Ok(Json(snap))
}

async fn flow_display_page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, id)): Path<(String, String)>,
    Query(q): Query<RangeQuery>,
) -> Result<Json<DisplayPageReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_flow_chat(&state, &flow)?;
    let page = run_blocking(
        move || hub.display_page(&id, q.start, q.end),
        map_chat_error,
    )
    .await?;
    Ok(Json(page))
}

async fn flow_agent_run_page(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, run_id)): Path<(String, String)>,
    Query(q): Query<RangeQuery>,
) -> Result<Json<AgentRunPageReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_flow_chat(&state, &flow)?;
    let page = run_blocking(
        move || hub.agent_run_page(&run_id, q.start, q.end),
        map_chat_error,
    )
    .await?;
    Ok(Json(page))
}

async fn list_flow_models(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(flow): Path<String>,
) -> Result<Json<ModelsListReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_flow_chat(&state, &flow)?;
    let models = run_blocking(move || hub.list_models(), map_chat_error).await?;
    Ok(Json(models))
}

async fn select_flow_model(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(flow): Path<String>,
    body: Result<Json<SelectModelRequest>, JsonRejection>,
) -> Result<Json<SelectModelReply>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_flow_chat(&state, &flow)?;
    let reply = run_blocking(move || hub.select_model(req), map_chat_error).await?;
    Ok(Json(reply))
}

async fn submit_flow_turn(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, id)): Path<(String, String)>,
    body: Result<Json<SubmitTurnRequest>, JsonRejection>,
) -> Result<Json<SubmitTurnReply>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_flow_chat(&state, &flow)?;
    let reply = run_blocking(move || hub.submit_turn(&id, req), map_chat_error).await?;
    Ok(Json(reply))
}

async fn queue_flow_input(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, id)): Path<(String, String)>,
    body: Result<Json<QueueInputRequest>, JsonRejection>,
) -> Result<Json<QueueInputReply>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_flow_chat(&state, &flow)?;
    let reply = run_blocking(move || hub.queue_input(&id, req), map_chat_error).await?;
    Ok(Json(reply))
}

async fn withdraw_flow_queue(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, id)): Path<(String, String)>,
    body: Result<Json<WithdrawRequest>, JsonRejection>,
) -> Result<Json<WithdrawReply>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_flow_chat(&state, &flow)?;
    let reply = run_blocking(move || hub.withdraw_queue(&id, req), map_chat_error).await?;
    Ok(Json(reply))
}

async fn steer_flow_input(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, id)): Path<(String, String)>,
    body: Result<Json<SteerInputRequest>, JsonRejection>,
) -> Result<Json<SteerInputReply>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_flow_chat(&state, &flow)?;
    let reply = run_blocking(move || hub.steer_input(&id, req), map_chat_error).await?;
    Ok(Json(reply))
}

async fn withdraw_flow_steer(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, id)): Path<(String, String)>,
    body: Result<Json<WithdrawRequest>, JsonRejection>,
) -> Result<Json<WithdrawReply>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_flow_chat(&state, &flow)?;
    let reply = run_blocking(move || hub.withdraw_steer(&id, req), map_chat_error).await?;
    Ok(Json(reply))
}

async fn respond_flow_tool_confirmation(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, id, confirmation_id)): Path<(String, String, String)>,
    body: Result<Json<RespondToolConfirmationRequest>, JsonRejection>,
) -> Result<Json<RespondToolConfirmationReply>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_flow_chat(&state, &flow)?;
    let reply = run_blocking(
        move || hub.respond_tool_confirmation(&id, &confirmation_id, req),
        map_chat_error,
    )
    .await?;
    Ok(Json(reply))
}

async fn cancel_flow_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, id)): Path<(String, String)>,
) -> Result<Json<SessionSnapshot>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_flow_chat(&state, &flow)?;
    let snap = run_blocking(move || hub.cancel_session(&id), map_chat_error).await?;
    Ok(Json(snap))
}

async fn retry_flow_turn(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, id)): Path<(String, String)>,
    body: Result<Json<RetryTurnRequest>, JsonRejection>,
) -> Result<Json<SubmitTurnReply>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_flow_chat(&state, &flow)?;
    let reply = run_blocking(move || hub.retry_turn(&id, req), map_chat_error).await?;
    Ok(Json(reply))
}

async fn recover_flow_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((flow, id)): Path<(String, String)>,
    body: Result<Json<RecoveryRequest>, JsonRejection>,
) -> Result<Json<SessionSnapshot>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_flow_chat(&state, &flow)?;
    let snap = run_blocking(move || hub.recover_session(&id, req), map_chat_error).await?;
    Ok(Json(snap))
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
    let hub = require_chat_for_session(&state, &id)?;
    let session = run_blocking(move || hub.update_session(&id, req), map_chat_error).await?;
    Ok(Json(session))
}

async fn delete_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<DeleteSessionReply>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_chat_for_session(&state, &id)?;
    let reply = run_blocking(move || hub.delete_session(&id), map_chat_error).await?;
    Ok(Json(reply))
}

async fn session_state(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<SessionSnapshot>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_chat_for_session(&state, &id)?;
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
    let hub = require_chat_for_session(&state, &id)?;
    let page = run_blocking(
        move || hub.display_page(&id, q.start, q.end),
        map_chat_error,
    )
    .await?;
    Ok(Json(page))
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
    let hub = require_chat_for_session(&state, &id)?;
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
    let hub = require_chat_for_session(&state, &id)?;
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
    let hub = require_chat_for_session(&state, &id)?;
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
    let hub = require_chat_for_session(&state, &id)?;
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
    let hub = require_chat_for_session(&state, &id)?;
    let reply = run_blocking(move || hub.withdraw_steer(&id, req), map_chat_error).await?;
    Ok(Json(reply))
}

async fn respond_tool_confirmation(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((id, confirmation_id)): Path<(String, String)>,
    body: Result<Json<RespondToolConfirmationRequest>, JsonRejection>,
) -> Result<Json<RespondToolConfirmationReply>, ApiError> {
    require_auth(&state, &headers)?;
    let req = parse_body(body)?;
    let hub = require_chat_for_session(&state, &id)?;
    let reply = run_blocking(
        move || hub.respond_tool_confirmation(&id, &confirmation_id, req),
        map_chat_error,
    )
    .await?;
    Ok(Json(reply))
}

async fn cancel_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<SessionSnapshot>, ApiError> {
    require_auth(&state, &headers)?;
    let hub = require_chat_for_session(&state, &id)?;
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
    let hub = require_chat_for_session(&state, &id)?;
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
    let hub = require_chat_for_session(&state, &id)?;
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

    // Forward global events (chat model/reload updates, multi-flow registry updates, and schedule updates).
    let global_task: Option<JoinHandle<()>> = {
        let mut rx = state.backend.hub().subscribe_global();
        let tx = out_tx.clone();
        Some(tokio::spawn(async move {
            while let Ok(msg) = rx.recv().await {
                if tx.send(Outbound::Json(Box::new(msg))).await.is_err() {
                    break;
                }
            }
        }))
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
                    WsClientMessage::SubscribeRuns => match state.backend.mode() {
                        ServerMode::Workflow | ServerMode::MultiFlow => {
                            if let Some(old) = runs_task.take() {
                                old.abort();
                            }
                            let hub = state.backend.hub();
                            let mut rx = hub.subscribe_runs();
                            let runs = hub.list_all_runs();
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
                        ServerMode::Chat => {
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
                    } => match state.backend.mode() {
                        ServerMode::Chat | ServerMode::MultiFlow => {
                            let hub = match state.backend.mode() {
                                ServerMode::Chat => state.backend.hub().primary_chat_hub(),
                                ServerMode::MultiFlow => state
                                    .backend
                                    .hub()
                                    .find_chat_hub_for_session(&session_id)
                                    .ok(),
                                ServerMode::Workflow => None,
                            };
                            let Some(hub) = hub else {
                                let _ = send_json(
                                    &out_tx,
                                    WsServerMessage::Error(ErrorReply {
                                        code: ErrorCode::NotFound,
                                        message: format!("session `{session_id}` not found"),
                                    }),
                                )
                                .await;
                                continue;
                            };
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
                        ServerMode::Workflow => {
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
                        if let Ok(hub) = state.backend.hub().find_chat_hub_for_session(&session_id)
                        {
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
                        match (state.backend.mode(), &target) {
                            (
                                ServerMode::Workflow | ServerMode::MultiFlow,
                                ObservationTarget::Run { run_id },
                            ) => {
                                let Some(buffer) =
                                    state.backend.hub().observation_buffer_for_run(run_id)
                                else {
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
                                ServerMode::Chat | ServerMode::MultiFlow,
                                ObservationTarget::Session { session_id },
                            ) => {
                                let Some((initial, mut obs_rx)) = state
                                    .backend
                                    .hub()
                                    .subscribe_session_observation(session_id)
                                else {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{chat_hub::ChatHubConfig, workflow_hub::WorkflowHubConfig};
    use mf_protocol::ObservationFrameKind;
    use mf_runtime::{CompiledGraph, ValueType, WorkflowInputSchema, WorkflowManifest};
    use mf_tui::{chat::ChatOptions, run::RunOptions};
    use std::net::{Ipv4Addr, SocketAddr};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

    fn workflow_manifest() -> WorkflowManifest {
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

    fn chat_manifest() -> WorkflowManifest {
        let mut manifest = workflow_manifest();
        manifest.definition = serde_json::from_value(serde_json::json!({
            "version": "2026-10-03",
            "dependencies": {},
            "nodes": [{"id": "start", "kind": "builtin.llm", "config": {"model": "fixture-model"}}],
            "outputs": [
                {"name": "append", "node": "start", "port": "append"}
            ]
        }))
        .unwrap();
        manifest.descriptor.input_schema = serde_json::from_value(serde_json::json!({
            "inputs": {
                "start": {
                    "messages": {
                        "type": ValueType::List(Box::new(ValueType::Object)),
                        "required": true
                    }
                }
            },
            "stdin": {}
        }))
        .unwrap();
        manifest.descriptor.description = mf_runtime::describe_graph(&CompiledGraph {
            definition: manifest.definition.clone(),
            execution_order: vec!["start".into()],
            relations: Default::default(),
            children: Default::default(),
        })
        .unwrap();
        manifest
    }

    fn open_workflow_hub(dir: &std::path::Path, max_concurrent: usize) -> Arc<WorkflowHub> {
        let exe = dir.join("wf-bin");
        std::fs::write(&exe, elf_with_manifest(&workflow_manifest())).unwrap();
        let mut cfg = WorkflowHubConfig::new(exe, RunOptions::default());
        cfg.max_concurrent_runs = max_concurrent;
        WorkflowHub::open(cfg).unwrap()
    }

    fn open_chat_hub(dir: &std::path::Path) -> Arc<ChatHub> {
        let exe = dir.join("chat-bin");
        std::fs::write(&exe, elf_with_manifest(&chat_manifest())).unwrap();
        let cfg = ChatHubConfig::new(
            exe,
            ChatOptions {
                database_path: dir.join("chat.sqlite"),
                profile: "default".into(),
                run: RunOptions::default(),
            },
        );
        ChatHub::open(cfg).unwrap()
    }

    async fn spawn_tcp_server(
        state: Arc<AppState>,
    ) -> (SocketAddr, oneshot::Sender<()>, JoinHandle<()>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = build_router(state, None);
        let (tx, rx) = oneshot::channel();
        let handle = tokio::spawn(serve_listeners(app, Some(listener), None, rx));
        (addr, tx, handle)
    }

    async fn raw_http_request(addr: SocketAddr, request: &str) -> String {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        String::from_utf8_lossy(&response).into_owned()
    }

    async fn raw_http_headers(addr: SocketAddr, request: &str) -> String {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        while !response.ends_with(b"\r\n\r\n") {
            let mut b = [0u8; 1];
            if stream.read_exact(&mut b).await.is_err() {
                break;
            }
            response.push(b[0]);
        }
        String::from_utf8_lossy(&response).into_owned()
    }

    async fn ws_connect(
        addr: SocketAddr,
        path_and_query: &str,
        bearer: Option<&str>,
    ) -> tokio::net::TcpStream {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut req = format!(
            "GET {path_and_query} HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n"
        );
        if let Some(token) = bearer {
            req.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut header_buf = Vec::new();
        while !header_buf.ends_with(b"\r\n\r\n") {
            let mut b = [0u8; 1];
            stream.read_exact(&mut b).await.unwrap();
            header_buf.push(b[0]);
        }
        let header_str = String::from_utf8_lossy(&header_buf);
        assert!(
            header_str.starts_with("HTTP/1.1 101"),
            "expected 101 Switching Protocols, got: {header_str}"
        );
        stream
    }

    async fn ws_send_frame(stream: &mut tokio::net::TcpStream, opcode: u8, payload: &[u8]) {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | (opcode & 0x0f));
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | (len as u8));
        } else if len <= usize::from(u16::MAX) {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        frame.extend_from_slice(&[0u8; 4]);
        frame.extend_from_slice(payload);
        stream.write_all(&frame).await.unwrap();
    }

    async fn ws_send_json(stream: &mut tokio::net::TcpStream, msg: &WsClientMessage) {
        let body = serde_json::to_vec(msg).unwrap();
        ws_send_frame(stream, 0x1, &body).await;
    }

    async fn ws_read_frame(stream: &mut tokio::net::TcpStream) -> Option<(u8, Vec<u8>)> {
        let mut hdr = [0u8; 2];
        if stream.read_exact(&mut hdr).await.is_err() {
            return None;
        }
        let opcode = hdr[0] & 0x0f;
        let masked = (hdr[1] & 0x80) != 0;
        let payload_len = match hdr[1] & 0x7f {
            126 => {
                let mut ext = [0u8; 2];
                stream.read_exact(&mut ext).await.ok()?;
                usize::from(u16::from_be_bytes(ext))
            }
            127 => {
                let mut ext = [0u8; 8];
                stream.read_exact(&mut ext).await.ok()?;
                usize::try_from(u64::from_be_bytes(ext)).ok()?
            }
            n => usize::from(n),
        };
        let mask = if masked {
            let mut m = [0u8; 4];
            stream.read_exact(&mut m).await.ok()?;
            Some(m)
        } else {
            None
        };
        let mut payload = vec![0u8; payload_len];
        stream.read_exact(&mut payload).await.ok()?;
        if let Some(m) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i % 4];
            }
        }
        Some((opcode, payload))
    }

    async fn ws_read_json(stream: &mut tokio::net::TcpStream) -> WsServerMessage {
        loop {
            let (opcode, payload) =
                tokio::time::timeout(Duration::from_secs(5), ws_read_frame(stream))
                    .await
                    .expect("timed out waiting for ws frame")
                    .expect("ws stream closed unexpectedly");
            if opcode == 0x1 {
                return serde_json::from_slice(&payload).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn run_blocking_reports_worker_panic_as_internal_error() {
        let err = run_blocking(
            || -> Result<(), ()> { panic!("worker failure") },
            |()| unreachable!(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(err.1.0.code, ErrorCode::Internal);
    }

    #[tokio::test]
    async fn workflow_http_endpoints_handle_auth_body_errors_mode_mismatch_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        let hub = open_workflow_hub(dir.path(), 0);
        let token = "secret-workflow-token-0123456789";
        let state = Arc::new(AppState {
            backend: ServerBackend::workflow(Arc::clone(&hub)),
            auth: AuthConfig::Token(token.into()),
            tickets: WsTicketStore::default(),
            loopback_web_authority: None,
        });
        let (addr, shutdown, server) = spawn_tcp_server(state).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://{addr}");

        // Health is unauthenticated.
        let health = client
            .get(format!("{base}/api/v1/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(health.status().as_u16(), 200);

        // Protected endpoints require auth.
        let unauth = client
            .post(format!("{base}/api/v1/ws-ticket"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status().as_u16(), 401);

        // Authorized ticket issuance.
        let ticket_resp = client
            .post(format!("{base}/api/v1/ws-ticket"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(ticket_resp.status().as_u16(), 200);
        let ticket: WsTicketReply = ticket_resp.json().await.unwrap();
        assert!(!ticket.ticket.is_empty());
        assert_eq!(ticket.expires_in_secs, WS_TICKET_TTL.as_secs());

        // List runs succeeds in workflow mode.
        let runs_resp = client
            .get(format!("{base}/api/v1/runs"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(runs_resp.status().as_u16(), 200);
        let runs: RunsListReply = runs_resp.json().await.unwrap();
        assert!(runs.runs.is_empty());

        // Chat routes reject workflow mode.
        let chat_on_wf = client
            .get(format!("{base}/api/v1/sessions"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(chat_on_wf.status().as_u16(), 400);
        let err: ErrorReply = chat_on_wf.json().await.unwrap();
        assert_eq!(err.code, ErrorCode::BadRequest);

        // Malformed JSON body -> 400 BadRequest.
        let bad_json = client
            .post(format!("{base}/api/v1/runs"))
            .bearer_auth(token)
            .header("content-type", "application/json")
            .body("{invalid")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_json.status().as_u16(), 400);
        assert_eq!(
            bad_json.json::<ErrorReply>().await.unwrap().code,
            ErrorCode::BadRequest
        );

        // Oversized body (> 2 MiB) -> 413 PayloadTooLarge.
        let huge = vec![b'a'; MAX_BODY_BYTES + 128];
        let too_large = client
            .post(format!("{base}/api/v1/runs"))
            .bearer_auth(token)
            .header("content-type", "application/json")
            .body(huge)
            .send()
            .await
            .unwrap();
        assert_eq!(too_large.status().as_u16(), 413);
        assert_eq!(
            too_large.json::<ErrorReply>().await.unwrap().code,
            ErrorCode::PayloadTooLarge
        );

        // Start run fails with capacity (max_concurrent = 0) -> 429 CapacityExceeded.
        let cap_resp = client
            .post(format!("{base}/api/v1/runs"))
            .bearer_auth(token)
            .json(&StartRunRequest::default())
            .send()
            .await
            .unwrap();
        assert_eq!(cap_resp.status().as_u16(), 429);
        assert_eq!(
            cap_resp.json::<ErrorReply>().await.unwrap().code,
            ErrorCode::CapacityExceeded
        );

        // Missing run_id on get/output/cancel -> 404 NotFound.
        for resp in [
            client
                .get(format!("{base}/api/v1/runs/missing"))
                .bearer_auth(token)
                .send()
                .await
                .unwrap(),
            client
                .get(format!("{base}/api/v1/runs/missing/output"))
                .bearer_auth(token)
                .send()
                .await
                .unwrap(),
            client
                .post(format!("{base}/api/v1/runs/missing/cancel"))
                .bearer_auth(token)
                .send()
                .await
                .unwrap(),
        ] {
            assert_eq!(resp.status().as_u16(), 404);
            assert_eq!(
                resp.json::<ErrorReply>().await.unwrap().code,
                ErrorCode::NotFound
            );
        }

        // Removing the executable makes workflow reload fail -> 500 Internal.
        std::fs::remove_file(dir.path().join("wf-bin")).unwrap();
        let reload_err = client
            .post(format!("{base}/api/v1/reload"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(reload_err.status().as_u16(), 500);
        assert_eq!(
            reload_err.json::<ErrorReply>().await.unwrap().code,
            ErrorCode::Internal
        );

        // WebSocket upgrade without credentials returns 401.
        let ws_unauth = raw_http_headers(
            addr,
            &format!(
                "GET /api/v1/ws HTTP/1.1\r\n\
                 Host: {addr}\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade, close\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                 Sec-WebSocket-Version: 13\r\n\r\n"
            ),
        )
        .await;
        assert!(ws_unauth.starts_with("HTTP/1.1 401"));

        let _ = shutdown.send(());
        let _ = server.await;
        hub.shutdown();
    }

    #[tokio::test]
    async fn chat_http_endpoints_cover_mode_mismatch_sessions_models_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let hub = open_chat_hub(dir.path());
        let state = Arc::new(AppState {
            backend: ServerBackend::chat(Arc::clone(&hub)),
            auth: AuthConfig::Disabled,
            tickets: WsTicketStore::default(),
            loopback_web_authority: None,
        });
        let (addr, shutdown, server) = spawn_tcp_server(state).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://{addr}");

        // Workflow routes reject chat mode.
        let wf_on_chat = client
            .get(format!("{base}/api/v1/runs"))
            .send()
            .await
            .unwrap();
        assert_eq!(wf_on_chat.status().as_u16(), 400);

        // List sessions without query parameters uses default_page_limit().
        let list_resp = client
            .get(format!("{base}/api/v1/sessions"))
            .send()
            .await
            .unwrap();
        assert_eq!(list_resp.status().as_u16(), 200);

        // Create and update a session.
        let created: SessionInfo = client
            .post(format!("{base}/api/v1/sessions"))
            .json(&CreateSessionRequest {
                title: Some("Initial".into()),
                ..Default::default()
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

        let updated: SessionInfo = client
            .patch(format!("{base}/api/v1/sessions/{}", created.id))
            .json(&UpdateSessionRequest {
                title: Some("Renamed".into()),
                archived: Some(false),
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(updated.title, "Renamed");

        // Display page without query parameters uses default_range_end().
        let messages_resp = client
            .get(format!("{base}/api/v1/sessions/{}/messages", created.id))
            .send()
            .await
            .unwrap();
        assert_eq!(messages_resp.status().as_u16(), 200);

        // Agent run page for unknown run hits handler and error mapping.
        let agent_resp = client
            .get(format!("{base}/api/v1/agent-runs/nonexistent"))
            .send()
            .await
            .unwrap();
        assert!(agent_resp.status().as_u16() >= 400);

        // Delete session succeeds, then returns 404 on repeat.
        let del_resp: DeleteSessionReply = client
            .delete(format!("{base}/api/v1/sessions/{}", created.id))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(del_resp.id, created.id);
        assert!(del_resp.removed);
        assert_eq!(del_resp.title.as_deref(), Some("Renamed"));
        let del_missing = client
            .delete(format!("{base}/api/v1/sessions/{}", created.id))
            .send()
            .await
            .unwrap();
        assert_eq!(del_missing.status().as_u16(), 404);

        // List and select models hit chat handlers (fixture has no model selection ports -> 400).
        let models_resp = client
            .get(format!("{base}/api/v1/models"))
            .send()
            .await
            .unwrap();
        assert_eq!(models_resp.status().as_u16(), 400);

        let select_resp = client
            .post(format!("{base}/api/v1/models/select"))
            .json(&SelectModelRequest {
                model: "test-model".into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(select_resp.status().as_u16(), 400);

        let _ = shutdown.send(());
        let _ = server.await;
        hub.shutdown();
    }

    #[tokio::test]
    async fn loopback_web_guard_enforces_host_and_same_origin_policies() {
        let dir = tempfile::tempdir().unwrap();
        let hub = open_workflow_hub(dir.path(), 1);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(AppState {
            backend: ServerBackend::workflow(Arc::clone(&hub)),
            auth: AuthConfig::Disabled,
            tickets: WsTicketStore::default(),
            loopback_web_authority: Some(addr.to_string()),
        });
        let app = build_router(state, None);
        let (shutdown, rx) = oneshot::channel();
        let server = tokio::spawn(serve_listeners(app, Some(listener), None, rx));

        let bad_host = raw_http_request(
            addr,
            "GET /api/v1/health HTTP/1.1\r\nHost: evil.local:80\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(bad_host.starts_with("HTTP/1.1 403"));
        assert!(bad_host.contains("invalid Host header"));

        let bad_origin = raw_http_request(
            addr,
            &format!(
                "GET /api/v1/health HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://evil.local\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(bad_origin.starts_with("HTTP/1.1 403"));
        assert!(bad_origin.contains("cross-origin request rejected"));

        let missing_origin = raw_http_request(
            addr,
            &format!(
                "POST /api/v1/reload HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(missing_origin.starts_with("HTTP/1.1 403"));
        assert!(missing_origin.contains("same-origin Origin header required"));

        let ok_post = raw_http_request(
            addr,
            &format!(
                "POST /api/v1/reload HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(ok_post.starts_with("HTTP/1.1 200"));

        let _ = shutdown.send(());
        let _ = server.await;
        hub.shutdown();
    }

    #[tokio::test]
    async fn serve_listeners_handles_unix_only_listener() {
        let dir = tempfile::tempdir().unwrap();
        let hub = open_workflow_hub(dir.path(), 1);
        let sock_path = dir.path().join("mf-http-test.sock");
        let unix = UnixListener::bind(&sock_path).unwrap();
        let state = Arc::new(AppState {
            backend: ServerBackend::workflow(Arc::clone(&hub)),
            auth: AuthConfig::Disabled,
            tickets: WsTicketStore::default(),
            loopback_web_authority: None,
        });
        let app = build_router(state, None);
        let (shutdown, rx) = oneshot::channel();
        let server = tokio::spawn(serve_listeners(app, None, Some(unix), rx));

        let mut stream = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
        stream
            .write_all(
                b"GET /api/v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(text.starts_with("HTTP/1.1 200"));
        assert!(text.contains("\"workflow\""));

        let _ = shutdown.send(());
        let _ = server.await;
        hub.shutdown();
    }

    #[tokio::test]
    async fn ws_workflow_mode_handles_commands_errors_and_control_frames() {
        let dir = tempfile::tempdir().unwrap();
        let hub = open_workflow_hub(dir.path(), 1);
        let state = Arc::new(AppState {
            backend: ServerBackend::workflow(Arc::clone(&hub)),
            auth: AuthConfig::Disabled,
            tickets: WsTicketStore::default(),
            loopback_web_authority: None,
        });
        let (addr, shutdown, server) = spawn_tcp_server(state).await;

        let mut ws = ws_connect(addr, "/api/v1/ws", None).await;

        // Invalid JSON command.
        ws_send_frame(&mut ws, 0x1, b"not-json").await;
        match ws_read_json(&mut ws).await {
            WsServerMessage::Error(err) => assert_eq!(err.code, ErrorCode::BadRequest),
            other => panic!("unexpected message: {other:?}"),
        }

        // Binary and Pong frames are ignored.
        ws_send_frame(&mut ws, 0x2, &[1, 2, 3]).await;
        ws_send_frame(&mut ws, 0xA, &[]).await;

        // Ping -> Pong.
        ws_send_json(&mut ws, &WsClientMessage::Ping { nonce: 77 }).await;
        match ws_read_json(&mut ws).await {
            WsServerMessage::Pong { nonce } => assert_eq!(nonce, 77),
            other => panic!("unexpected message: {other:?}"),
        }

        // SubscribeRuns + UnsubscribeRuns.
        ws_send_json(&mut ws, &WsClientMessage::SubscribeRuns).await;
        assert!(matches!(
            ws_read_json(&mut ws).await,
            WsServerMessage::RunsSnapshot { .. }
        ));
        ws_send_json(&mut ws, &WsClientMessage::UnsubscribeRuns).await;

        // SubscribeSession on workflow server -> BadRequest.
        ws_send_json(
            &mut ws,
            &WsClientMessage::SubscribeSession {
                session_id: "s1".into(),
                after_seq: None,
            },
        )
        .await;
        match ws_read_json(&mut ws).await {
            WsServerMessage::Error(err) => assert_eq!(err.code, ErrorCode::BadRequest),
            other => panic!("unexpected message: {other:?}"),
        }

        // SubscribeObservation missing run -> NotFound.
        ws_send_json(
            &mut ws,
            &WsClientMessage::SubscribeObservation {
                target: ObservationTarget::Run {
                    run_id: "missing".into(),
                },
                enabled: true,
                after_seq: None,
            },
        )
        .await;
        match ws_read_json(&mut ws).await {
            WsServerMessage::Error(err) => assert_eq!(err.code, ErrorCode::NotFound),
            other => panic!("unexpected message: {other:?}"),
        }

        // SubscribeObservation mode mismatch (Session on workflow server) -> BadRequest.
        ws_send_json(
            &mut ws,
            &WsClientMessage::SubscribeObservation {
                target: ObservationTarget::Session {
                    session_id: "s1".into(),
                },
                enabled: true,
                after_seq: None,
            },
        )
        .await;
        match ws_read_json(&mut ws).await {
            WsServerMessage::Error(err) => assert_eq!(err.code, ErrorCode::BadRequest),
            other => panic!("unexpected message: {other:?}"),
        }

        // Unsupported protocol version returns Error and closes.
        ws_send_json(
            &mut ws,
            &WsClientMessage::Hello {
                client_id: "c1".into(),
                protocol_version: PROTOCOL_VERSION + 99,
            },
        )
        .await;
        match ws_read_json(&mut ws).await {
            WsServerMessage::Error(err) => {
                assert_eq!(err.code, ErrorCode::BadRequest);
                assert!(err.message.contains("unsupported protocol version"));
            }
            other => panic!("unexpected message: {other:?}"),
        }

        let _ = shutdown.send(());
        let _ = server.await;
        hub.shutdown();
    }

    #[tokio::test]
    async fn ws_chat_mode_handles_ticket_replay_mode_mismatch_and_missing_session() {
        let dir = tempfile::tempdir().unwrap();
        let hub = open_chat_hub(dir.path());
        let session = hub
            .create_session(CreateSessionRequest {
                title: Some("One".into()),
                ..Default::default()
            })
            .unwrap();
        hub.update_session(
            &session.id,
            UpdateSessionRequest {
                title: Some("Two".into()),
                archived: None,
            },
        )
        .unwrap();

        let state = Arc::new(AppState {
            backend: ServerBackend::chat(Arc::clone(&hub)),
            auth: AuthConfig::Token("chat-token-0123456789abcdef".into()),
            tickets: WsTicketStore::default(),
            loopback_web_authority: None,
        });
        let ticket = state.tickets.issue();
        let (addr, shutdown, server) = spawn_tcp_server(state).await;

        let mut ws = ws_connect(addr, &format!("/api/v1/ws?ticket={ticket}"), None).await;

        // SubscribeRuns on chat server -> BadRequest.
        ws_send_json(&mut ws, &WsClientMessage::SubscribeRuns).await;
        match ws_read_json(&mut ws).await {
            WsServerMessage::Error(err) => assert_eq!(err.code, ErrorCode::BadRequest),
            other => panic!("unexpected message: {other:?}"),
        }

        // SubscribeSession missing session -> NotFound.
        ws_send_json(
            &mut ws,
            &WsClientMessage::SubscribeSession {
                session_id: "does-not-exist".into(),
                after_seq: None,
            },
        )
        .await;
        match ws_read_json(&mut ws).await {
            WsServerMessage::Error(err) => assert_eq!(err.code, ErrorCode::NotFound),
            other => panic!("unexpected message: {other:?}"),
        }

        // SubscribeSession with after_seq = Some(0) replays buffered SessionUpdated event.
        ws_send_json(
            &mut ws,
            &WsClientMessage::SubscribeSession {
                session_id: session.id.clone(),
                after_seq: Some(0),
            },
        )
        .await;
        match ws_read_json(&mut ws).await {
            WsServerMessage::SessionEvent { envelope } => {
                assert_eq!(envelope.session_id, session.id);
                assert_eq!(envelope.seq, 1);
            }
            other => panic!("unexpected message: {other:?}"),
        }

        // SubscribeObservation with Run target on chat server -> BadRequest.
        ws_send_json(
            &mut ws,
            &WsClientMessage::SubscribeObservation {
                target: ObservationTarget::Run {
                    run_id: "r1".into(),
                },
                enabled: true,
                after_seq: None,
            },
        )
        .await;
        match ws_read_json(&mut ws).await {
            WsServerMessage::Error(err) => assert_eq!(err.code, ErrorCode::BadRequest),
            other => panic!("unexpected message: {other:?}"),
        }

        // Subscribe and disable session observation.
        ws_send_json(
            &mut ws,
            &WsClientMessage::SubscribeObservation {
                target: ObservationTarget::Session {
                    session_id: session.id.clone(),
                },
                enabled: true,
                after_seq: None,
            },
        )
        .await;
        ws_send_json(
            &mut ws,
            &WsClientMessage::SubscribeObservation {
                target: ObservationTarget::Session {
                    session_id: session.id.clone(),
                },
                enabled: false,
                after_seq: None,
            },
        )
        .await;
        ws_send_frame(&mut ws, 0x8, &[]).await;

        let _ = shutdown.send(());
        let _ = server.await;
        hub.shutdown();
    }

    #[tokio::test]
    async fn spawn_observation_forwarder_handles_backpressure_disconnects_and_lag() {
        let target = ObservationTarget::Run {
            run_id: "r1".into(),
        };

        // 1. Receiver already closed when sending ObservationStarted.
        let buf = ObservationBuffer::new(
            target.clone(),
            "r1".into(),
            "wf".into(),
            serde_json::json!({}),
            64 * 1024,
        );
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        spawn_observation_forwarder(target.clone(), buf, None, tx)
            .await
            .unwrap();

        // 2. Receiver closed before replay stderr.
        let buf = ObservationBuffer::new(
            target.clone(),
            "r1".into(),
            "wf".into(),
            serde_json::json!({}),
            64 * 1024,
        );
        buf.push_output(ObservationStream::Stderr, "replay-err".into());
        buf.mark_finished(Some(0), None, 1, None);
        let (tx, mut rx) = mpsc::channel(1);
        let handle = spawn_observation_forwarder(target.clone(), buf, None, tx);
        assert!(rx.recv().await.is_some());
        drop(rx);
        handle.await.unwrap();

        // 3. Receiver closed before replay frames.
        let buf = ObservationBuffer::new(
            target.clone(),
            "r1".into(),
            "wf".into(),
            serde_json::json!({}),
            64 * 1024,
        );
        buf.push_frame(ObservationFrameKind::Logs, &[1, 2, 3]);
        buf.push_frame(ObservationFrameKind::Logs, &[4, 5, 6]);
        buf.mark_finished(Some(0), None, 1, None);
        let (tx, mut rx) = mpsc::channel(1);
        let handle = spawn_observation_forwarder(target.clone(), buf, None, tx);
        assert!(rx.recv().await.is_some());
        drop(rx);
        handle.await.unwrap();

        // 4. Stale seq skipped (after_seq > pushed seq) and try_send failure breaks loop.
        let buf = ObservationBuffer::new(
            target.clone(),
            "r1".into(),
            "wf".into(),
            serde_json::json!({}),
            64 * 1024,
        );
        let (tx, mut rx) = mpsc::channel(1);
        let handle = spawn_observation_forwarder(target.clone(), buf.clone(), Some(2), tx);
        assert!(rx.recv().await.is_some()); // ObservationStarted
        buf.push_frame(ObservationFrameKind::Logs, &[1]); // seq 1 <= 2 (skipped)
        buf.push_frame(ObservationFrameKind::Logs, &[2]); // seq 2 <= 2 (skipped)
        buf.push_frame(ObservationFrameKind::Logs, &[3]); // seq 3 fills cap-1 channel
        buf.push_frame(ObservationFrameKind::Logs, &[4]); // seq 4 fails try_send -> breaks
        handle.await.unwrap();

        // 5. Live output send failure when receiver drops.
        let buf = ObservationBuffer::new(
            target.clone(),
            "r1".into(),
            "wf".into(),
            serde_json::json!({}),
            64 * 1024,
        );
        let (tx, mut rx) = mpsc::channel(1);
        let handle = spawn_observation_forwarder(target.clone(), buf.clone(), None, tx);
        assert!(rx.recv().await.is_some()); // ObservationStarted
        drop(rx);
        buf.push_output(ObservationStream::Stderr, "live-err".into());
        handle.await.unwrap();

        // 6. Broadcast lag emits Stale error and stops.
        let buf = ObservationBuffer::new(
            target.clone(),
            "r1".into(),
            "wf".into(),
            serde_json::json!({}),
            1024 * 1024,
        );
        let (tx, mut rx) = mpsc::channel(32);
        let handle = spawn_observation_forwarder(target, buf.clone(), None, tx);
        assert!(rx.recv().await.is_some()); // ObservationStarted
        for i in 0..300u32 {
            buf.push_frame(ObservationFrameKind::Logs, &i.to_be_bytes());
        }
        let lagged = rx.recv().await.unwrap();
        match lagged {
            Outbound::Json(msg) => match *msg {
                WsServerMessage::Error(err) => assert_eq!(err.code, ErrorCode::Stale),
                other => panic!("expected Stale error, got {other:?}"),
            },
            Outbound::Binary(_) => panic!("expected Stale JSON error, got binary frame"),
        }
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn multi_flow_http_and_ws_endpoints_cover_flow_scoped_routes_and_errors() {
        use crate::server::multi_flow_hub::{InitialFlowSpec, MultiFlowHubConfig};
        use mf_protocol::flows::FlowKind;

        let dir = tempfile::tempdir().unwrap();
        let wf_exe = dir.path().join("wf-bin");
        let chat_exe = dir.path().join("chat-bin");
        std::fs::write(&wf_exe, elf_with_manifest(&workflow_manifest())).unwrap();
        std::fs::write(&chat_exe, elf_with_manifest(&chat_manifest())).unwrap();

        let hub = MultiFlowHub::open(MultiFlowHubConfig {
            initial_flows: vec![
                InitialFlowSpec {
                    name: "wf".into(),
                    kind: FlowKind::Workflow,
                    executable: wf_exe,
                    run_options: RunOptions::default(),
                    chat_db: None,
                    chat_profile: None,
                    max_concurrent_runs: Some(1),
                    max_active_sessions: None,
                    autostart: false,
                    restart_policy: mf_protocol::workflow::RestartPolicy::Never,
                },
                InitialFlowSpec {
                    name: "chat".into(),
                    kind: FlowKind::Chat,
                    executable: chat_exe,
                    run_options: RunOptions::default(),
                    chat_db: None,
                    chat_profile: None,
                    max_concurrent_runs: None,
                    max_active_sessions: Some(1),
                    autostart: false,
                    restart_policy: mf_protocol::workflow::RestartPolicy::Never,
                },
            ],
            ..Default::default()
        })
        .unwrap();

        let state = Arc::new(AppState {
            backend: ServerBackend::multi_flow(Arc::clone(&hub)),
            auth: AuthConfig::Disabled,
            tickets: WsTicketStore::default(),
            loopback_web_authority: None,
        });
        let (addr, shutdown, server) = spawn_tcp_server(state).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://{addr}");

        // Top-level reload rejected in MultiFlow mode.
        assert_eq!(
            client
                .post(format!("{base}/api/v1/reload"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );

        // GET /api/v1/flows/{flow} (found + not found) & GET /api/v1/flows/{flow}/runs.
        assert_eq!(
            client
                .get(format!("{base}/api/v1/flows/wf"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            client
                .get(format!("{base}/api/v1/flows/missing"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            client
                .get(format!("{base}/api/v1/flows/wf/runs"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        // Flow-scoped run not-found error mapping on get/output/cancel.
        assert_eq!(
            client
                .get(format!("{base}/api/v1/flows/wf/runs/missing"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            client
                .get(format!("{base}/api/v1/flows/wf/runs/missing/output"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            client
                .post(format!("{base}/api/v1/flows/wf/runs/missing/cancel"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        // Spans & logs query endpoints (top-level & flow-scoped) map missing runs to 404.
        for path in [
            "/api/v1/runs/missing/spans",
            "/api/v1/runs/missing/logs",
            "/api/v1/flows/wf/runs/missing/spans?name=mf.workflow&limit=5",
            "/api/v1/flows/wf/runs/missing/logs?severity_min=9&limit=5",
        ] {
            assert_eq!(
                client
                    .get(format!("{base}{path}"))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::NOT_FOUND
            );
        }

        // Flow-scoped chat endpoints (create, update, state, messages, agent-runs, models,
        // select model, queue/withdraw, steer/withdraw, retry, recovery) + top-level session lookup.
        let created: SessionInfo = client
            .post(format!("{base}/api/v1/flows/chat/sessions"))
            .json(&CreateSessionRequest {
                title: Some("Initial".into()),
                ..Default::default()
            })
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let sid = created.id;

        assert_eq!(
            client
                .patch(format!("{base}/api/v1/flows/chat/sessions/{sid}"))
                .json(&UpdateSessionRequest {
                    title: Some("Renamed".into()),
                    archived: None,
                })
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            client
                .get(format!("{base}/api/v1/sessions/{sid}/state"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert!(
            client
                .get(format!("{base}/api/v1/flows/chat/agent-runs/missing"))
                .send()
                .await
                .unwrap()
                .status()
                .is_client_error()
                || client
                    .get(format!("{base}/api/v1/flows/chat/agent-runs/missing"))
                    .send()
                    .await
                    .unwrap()
                    .status()
                    .is_server_error()
        );
        assert_eq!(
            client
                .get(format!("{base}/api/v1/flows/chat/models"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .post(format!("{base}/api/v1/flows/chat/models/select"))
                .json(&SelectModelRequest { model: "m".into() })
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .post(format!("{base}/api/v1/flows/chat/sessions/{sid}/queue"))
                .json(&QueueInputRequest {
                    text: "next".into(),
                    expected_revision: None,
                    client_id: None,
                })
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .delete(format!("{base}/api/v1/flows/chat/sessions/{sid}/queue"))
                .json(&WithdrawRequest {
                    id: None,
                    client_id: None,
                })
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            client
                .post(format!("{base}/api/v1/flows/chat/sessions/{sid}/steer"))
                .json(&SteerInputRequest {
                    text: "steer".into(),
                    expected_revision: None,
                    client_id: None,
                })
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .delete(format!("{base}/api/v1/flows/chat/sessions/{sid}/steer"))
                .json(&WithdrawRequest {
                    id: None,
                    client_id: None,
                })
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            client
                .post(format!(
                    "{base}/api/v1/flows/chat/sessions/{sid}/confirmations/confirm-1"
                ))
                .json(&RespondToolConfirmationRequest {
                    approved: true,
                    reason: "ok".into(),
                    expected_revision: None,
                    client_id: None,
                })
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .post(format!(
                    "{base}/api/v1/sessions/{sid}/confirmations/confirm-1"
                ))
                .json(&RespondToolConfirmationRequest {
                    approved: false,
                    reason: "no".into(),
                    expected_revision: None,
                    client_id: None,
                })
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .post(format!("{base}/api/v1/flows/chat/sessions/{sid}/retry"))
                .json(&RetryTurnRequest {
                    turn_id: None,
                    expected_revision: None,
                    client_id: None,
                })
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .post(format!("{base}/api/v1/flows/chat/sessions/{sid}/recovery"))
                .json(&RecoveryRequest {
                    action: mf_protocol::chat::RecoveryAction::Discard,
                    expected_revision: None,
                })
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );

        // WebSocket SubscribeSession and SubscribeObservation in MultiFlow mode (found & missing).
        let mut ws = ws_connect(addr, "/api/v1/ws", None).await;
        ws_send_json(
            &mut ws,
            &WsClientMessage::SubscribeSession {
                session_id: "missing-sess".into(),
                after_seq: None,
            },
        )
        .await;
        assert!(matches!(
            ws_read_json(&mut ws).await,
            WsServerMessage::Error(ErrorReply {
                code: ErrorCode::NotFound,
                ..
            })
        ));
        ws_send_json(
            &mut ws,
            &WsClientMessage::SubscribeSession {
                session_id: sid.clone(),
                after_seq: None,
            },
        )
        .await;
        assert!(matches!(
            ws_read_json(&mut ws).await,
            WsServerMessage::SessionSnapshot { .. }
        ));
        ws_send_json(
            &mut ws,
            &WsClientMessage::SubscribeObservation {
                target: ObservationTarget::Session {
                    session_id: "missing-sess".into(),
                },
                enabled: true,
                after_seq: None,
            },
        )
        .await;
        assert!(matches!(
            ws_read_json(&mut ws).await,
            WsServerMessage::Error(ErrorReply {
                code: ErrorCode::NotFound,
                ..
            })
        ));
        ws_send_json(
            &mut ws,
            &WsClientMessage::SubscribeObservation {
                target: ObservationTarget::Session {
                    session_id: sid.clone(),
                },
                enabled: true,
                after_seq: None,
            },
        )
        .await;
        ws_send_json(&mut ws, &WsClientMessage::Ping { nonce: 7 }).await;
        assert!(matches!(
            ws_read_json(&mut ws).await,
            WsServerMessage::Pong { nonce: 7 }
        ));

        // Delete flow session and verify GlobalEvent::SessionDeleted broadcast + 404 on repeat.
        let flow_del: DeleteSessionReply = client
            .delete(format!("{base}/api/v1/flows/chat/sessions/{sid}"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(flow_del.id, sid);
        assert!(flow_del.removed);
        assert_eq!(flow_del.title.as_deref(), Some("Renamed"));
        assert!(matches!(
            ws_read_json(&mut ws).await,
            WsServerMessage::GlobalEvent {
                event: mf_protocol::GlobalEvent::SessionDeleted { id, flow }
            } if id == sid && flow.as_deref() == Some("chat")
        ));
        assert_eq!(
            client
                .delete(format!("{base}/api/v1/flows/chat/sessions/{sid}"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );

        drop(ws);
        let _ = shutdown.send(());
        server.await.unwrap();
        hub.shutdown();
    }
}
