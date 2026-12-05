use crate::workbench::{self, Workbench};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequestParts, Request, State, rejection::JsonRejection},
    http::{StatusCode, Uri, header, request::Parts},
    middleware::{self, Next},
    response::IntoResponse,
    routing::{get, post},
};
use hyper::server::conn::http1;
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use mf_web_protocol::{Reply, Request as ChatRequest};
use std::{
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, task::JoinSet};

const CSP: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";
type ChatResponse = (StatusCode, Json<Reply>);

struct Server {
    authority: String,
    origin: String,
    assets: PathBuf,
    workbench: Mutex<Workbench>,
}

pub async fn serve(
    listener: TcpListener,
    assets: PathBuf,
    workbench: Workbench,
) -> std::io::Result<()> {
    let authority = listener.local_addr()?.to_string();
    let origin = format!("http://{authority}");
    println!("Open {origin}/");
    let state = Arc::new(Server {
        authority,
        origin,
        assets,
        workbench: Mutex::new(workbench),
    });
    let app = Router::new()
        .route(
            "/api/chat",
            post(chat).fallback(|| async { error(StatusCode::METHOD_NOT_ALLOWED, "Use POST.") }),
        )
        .fallback(get(serve_asset).head(use_get).fallback(use_get))
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(state.clone(), local_only))
        .with_state(state);

    // axum::serve has no socket cap or connection deadline. Bound idle sockets as well as requests.
    let mut connections = JoinSet::new();
    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            signal = &mut shutdown => return signal,
            Some(_) = connections.join_next(), if !connections.is_empty() => {},
            stream = listener.accept(), if connections.len() < 32 => {
                let (stream, _) = stream?;
                let service = TowerToHyperService::new(app.clone());
                connections.spawn(async move {
                    let connection = http1::Builder::new().serve_connection(TokioIo::new(stream), service);
                    let _ = tokio::time::timeout(Duration::from_secs(60), connection).await;
                });
            }
        }
    }
}

async fn local_only(
    State(state): State<Arc<Server>>,
    req: Request,
    next: Next,
) -> impl IntoResponse {
    // A loopback bind alone does not prevent requests through a rebound hostname.
    let response = if req
        .headers()
        .get(header::HOST)
        .is_some_and(|h| h == state.authority.as_str())
    {
        next.run(req).await
    } else {
        error(StatusCode::FORBIDDEN, "Invalid host.").into_response()
    };
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CONTENT_SECURITY_POLICY, CSP),
        ],
        response,
    )
}

struct SameOriginJson;

impl FromRequestParts<Arc<Server>> for SameOriginJson {
    type Rejection = ChatResponse;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<Server>,
    ) -> Result<Self, Self::Rejection> {
        if parts
            .headers
            .get(header::ORIGIN)
            .is_none_or(|h| h != state.origin.as_str())
        {
            return Err(error(StatusCode::FORBIDDEN, "Same-origin requests only."));
        }
        // Axum also accepts application/*+json; this endpoint only speaks application/json.
        if parts
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.split(';').next())
            != Some("application/json")
        {
            return Err(error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Expected application/json.",
            ));
        }
        Ok(Self)
    }
}

async fn chat(
    State(state): State<Arc<Server>>,
    _: SameOriginJson,
    body: Result<Json<ChatRequest>, JsonRejection>,
) -> ChatResponse {
    let action = match body {
        Ok(Json(action)) => action,
        Err(JsonRejection::BytesRejection(_)) => {
            return error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Invalid or oversized request body.",
            );
        }
        Err(_) => return error(StatusCode::BAD_REQUEST, "Invalid chat request."),
    };
    match tokio::task::spawn_blocking(move || {
        state
            .workbench
            .lock()
            .expect("workbench lock")
            .handle(action)
    })
    .await
    {
        Ok(Ok(reply)) => (StatusCode::OK, Json(reply)),
        Ok(Err(e @ workbench::Error::Stale)) => error(StatusCode::CONFLICT, e.to_string()),
        Ok(Err(e)) => error(StatusCode::BAD_REQUEST, e.to_string()),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Chat worker unavailable.",
        ),
    }
}

async fn use_get() -> impl IntoResponse {
    (
        [(header::ALLOW, "GET")],
        error(StatusCode::METHOD_NOT_ALLOWED, "Use GET."),
    )
}

async fn serve_asset(
    State(state): State<Arc<Server>>,
    uri: Uri,
) -> Result<impl IntoResponse, ChatResponse> {
    let missing = || error(StatusCode::NOT_FOUND, "Not found.");
    let (file, mime) = asset(uri.path()).ok_or_else(missing)?;
    let file = tokio::fs::canonicalize(state.assets.join(file))
        .await
        .map_err(|_| missing())?;
    if !file.starts_with(&state.assets) {
        return Err(missing());
    }
    let bytes = tokio::fs::read(file).await.map_err(|_| missing())?;
    Ok(([(header::CONTENT_TYPE, mime)], bytes))
}

pub fn asset(path: &str) -> Option<(&str, &'static str)> {
    match path {
        "/" | "/index.html" => Some(("index.html", "text/html; charset=utf-8")),
        "/boot.js" | "/chat.js" => Some((&path[1..], "text/javascript")),
        "/chat_bg.wasm" => Some(("chat_bg.wasm", "application/wasm")),
        _ => {
            let name = path.strip_prefix('/')?;
            (name.starts_with("snippets/")
                && name.ends_with(".js")
                && !name.contains(['%', '\\'])
                && Path::new(name)
                    .components()
                    .all(|c| matches!(c, Component::Normal(_))))
            .then_some((name, "text/javascript"))
        }
    }
}

fn error(status: StatusCode, message: impl Into<String>) -> ChatResponse {
    (
        status,
        Json(Reply::Error {
            message: message.into(),
        }),
    )
}
