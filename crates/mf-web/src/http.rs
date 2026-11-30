use crate::workbench::{self, Workbench};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Method, Request, Response, StatusCode, body::Incoming, header, server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use mf_web_protocol::Reply;
use std::{
    convert::Infallible,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, task::JoinSet};

type Output = Response<Full<Bytes>>;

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
    let server = Arc::new(Server {
        authority,
        origin,
        assets,
        workbench: Mutex::new(workbench),
    });
    let mut connections = JoinSet::new();
    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            signal = &mut shutdown => return signal,
            Some(_) = connections.join_next(), if !connections.is_empty() => {},
            stream = listener.accept(), if connections.len() < 32 => {
                let (stream, _) = stream?;
                let server = Arc::clone(&server);
                connections.spawn(async move {
                    let service = service_fn(move |req| {
                        let server = Arc::clone(&server);
                        async move { Ok::<_, Infallible>(server.handle(req).await) }
                    });
                    let connection = http1::Builder::new().serve_connection(TokioIo::new(stream), service);
                    let _ = tokio::time::timeout(Duration::from_secs(60), connection).await;
                });
            }
        }
    }
}

impl Server {
    async fn handle(self: Arc<Self>, request: Request<Incoming>) -> Output {
        let h = request.headers();
        // A loopback bind alone does not prevent requests through a rebound or foreign origin.
        if h.get(header::HOST).and_then(|v| v.to_str().ok()) != Some(&self.authority) {
            return error(StatusCode::FORBIDDEN, "Invalid host.");
        }
        let path = request.uri().path();
        if path == "/api/chat" {
            if request.method() != Method::POST {
                return error(StatusCode::METHOD_NOT_ALLOWED, "Use POST.");
            }
            if h.get(header::ORIGIN).and_then(|v| v.to_str().ok()) != Some(&self.origin) {
                return error(StatusCode::FORBIDDEN, "Same-origin requests only.");
            }
            if h.get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.split(';').next())
                != Some("application/json")
            {
                return error(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "Expected application/json.",
                );
            }
            let Ok(body) = Limited::new(request.into_body(), 2 * 1024 * 1024)
                .collect()
                .await
            else {
                return error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Invalid or oversized request body.",
                );
            };
            let Ok(action) = serde_json::from_slice(&body.to_bytes()) else {
                return error(StatusCode::BAD_REQUEST, "Invalid chat request.");
            };
            return match tokio::task::spawn_blocking(move || {
                self.workbench
                    .lock()
                    .expect("workbench lock")
                    .handle(action)
            })
            .await
            {
                Ok(Ok(reply)) => json(StatusCode::OK, reply),
                Ok(Err(workbench::Error::Stale)) => {
                    error(StatusCode::CONFLICT, workbench::Error::Stale.to_string())
                }
                Ok(Err(e)) => error(StatusCode::BAD_REQUEST, e.to_string()),
                Err(_) => error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Chat worker unavailable.",
                ),
            };
        }
        if request.method() != Method::GET {
            return error(StatusCode::METHOD_NOT_ALLOWED, "Use GET.");
        }
        let Some((file, mime)) = asset(path) else {
            return error(StatusCode::NOT_FOUND, "Not found.");
        };
        let Ok(file) = tokio::fs::canonicalize(self.assets.join(file)).await else {
            return error(StatusCode::NOT_FOUND, "Not found.");
        };
        if !file.starts_with(&self.assets) {
            return error(StatusCode::NOT_FOUND, "Not found.");
        }
        match tokio::fs::read(file).await {
            Ok(bytes) => response(StatusCode::OK, mime, bytes),
            Err(_) => error(StatusCode::NOT_FOUND, "Not found."),
        }
    }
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

fn error(status: StatusCode, message: impl Into<String>) -> Output {
    json(
        status,
        Reply::Error {
            message: message.into(),
        },
    )
}

fn json(status: StatusCode, reply: Reply) -> Output {
    response(
        status,
        "application/json",
        serde_json::to_vec(&reply).expect("serializable protocol reply"),
    )
}

fn response(status: StatusCode, mime: &str, bytes: Vec<u8>) -> Output {
    Response::builder().status(status).header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "no-store").header("X-Content-Type-Options", "nosniff")
        .header("Content-Security-Policy", "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'")
        .body(Full::new(bytes.into())).expect("fixed response headers")
}
