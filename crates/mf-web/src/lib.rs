//! Static browser workbench asset router mounted on the `mf-cli` chat server.

use axum::{
    Router,
    extract::{Request, State},
    http::{StatusCode, Uri, header},
    middleware::{self, Next},
    response::IntoResponse,
    routing::get,
};
use snafu::{ResultExt, Snafu};
use std::{
    io,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

const CSP: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self' ws: wss:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";

#[derive(Debug, Snafu)]
pub enum Error {
    #[snafu(display("could not {operation}: {source}"))]
    Io {
        operation: String,
        source: io::Error,
    },
}

/// Verified directory of built `miniflow-chat-ui` WASM assets.
#[derive(Clone, Debug)]
pub struct WebAssets {
    assets: PathBuf,
}

impl WebAssets {
    /// Resolve the assets shipped with this CLI, never files from the caller's working directory.
    pub fn installed() -> Result<Self, Error> {
        let exe = std::env::current_exe()
            .and_then(|p| p.canonicalize())
            .context(IoSnafu {
                operation: "locate the installed mf executable",
            })?;
        Self::from_dir(exe.with_file_name("../share/miniflow/chat-web"))
    }

    /// Verify and load web assets from an explicit directory.
    pub fn from_dir(path: PathBuf) -> Result<Self, Error> {
        let assets = path.canonicalize().with_context(|_| IoSnafu {
            operation: format!(
                "open web assets at {} (from source, run scripts/build-chat-web.sh first)",
                path.display()
            ),
        })?;
        for file in ["index.html", "boot.js", "chat.js", "chat_bg.wasm"] {
            std::fs::File::open(assets.join(file)).with_context(|_| IoSnafu {
                operation: format!("open web asset {file}"),
            })?;
        }
        Ok(Self { assets })
    }

    /// Build an Axum router that serves static chat-web assets with strict security headers.
    pub fn router(&self) -> Router {
        let root = Arc::new(self.assets.clone());
        Router::new()
            .fallback(get(serve_asset).head(use_get).fallback(use_get))
            .layer(middleware::from_fn(security_headers))
            .with_state(root)
    }
}

async fn security_headers(req: Request, next: Next) -> impl IntoResponse {
    let response = next.run(req).await;
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CONTENT_SECURITY_POLICY, CSP),
        ],
        response,
    )
}

async fn use_get() -> impl IntoResponse {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "GET")],
        "Use GET.",
    )
}

async fn serve_asset(
    State(root): State<Arc<PathBuf>>,
    uri: Uri,
) -> Result<impl IntoResponse, (StatusCode, &'static str)> {
    let missing = || (StatusCode::NOT_FOUND, "Not found.");
    let (file, mime) = asset(uri.path()).ok_or_else(missing)?;
    let file = tokio::fs::canonicalize(root.join(file))
        .await
        .map_err(|_| missing())?;
    if !file.starts_with(root.as_path()) {
        return Err(missing());
    }
    let bytes = tokio::fs::read(file).await.map_err(|_| missing())?;
    Ok(([(header::CONTENT_TYPE, mime)], bytes))
}

/// Map a request path to an allowed static web asset and its MIME type.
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
                    .all(|component| matches!(component, Component::Normal(_))))
            .then_some((name, "text/javascript"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::server::conn::http1;
    use hyper_util::{rt::TokioIo, service::TowerToHyperService};
    use std::net::Ipv4Addr;
    use tokio::net::TcpListener;

    #[test]
    fn asset_filter_allows_known_files_and_rejects_traversal() {
        assert_eq!(asset("/"), Some(("index.html", "text/html; charset=utf-8")));
        assert_eq!(
            asset("/chat_bg.wasm"),
            Some(("chat_bg.wasm", "application/wasm"))
        );
        assert_eq!(
            asset("/snippets/ely-123/inline.js"),
            Some(("snippets/ely-123/inline.js", "text/javascript"))
        );
        assert_eq!(asset("/snippets/../secret.js"), None);
        assert_eq!(asset("/snippets/%2e%2e/secret.js"), None);
        assert_eq!(asset("/etc/passwd"), None);
    }

    #[tokio::test]
    async fn router_serves_assets_with_security_headers() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["index.html", "boot.js", "chat.js", "chat_bg.wasm"] {
            std::fs::write(dir.path().join(name), format!("body:{name}")).unwrap();
        }
        let assets = WebAssets::from_dir(dir.path().to_path_buf()).unwrap();
        let app = assets.router();

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let service = TowerToHyperService::new(app);
            let _ = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client.get(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert!(
            resp.headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|csp| csp.contains("ws:") && csp.contains("wss:"))
        );
        assert_eq!(resp.text().await.unwrap(), "body:index.html");
        server.abort();
    }

    #[tokio::test]
    async fn router_rejects_non_get_methods_missing_assets_and_symlink_escapes() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["index.html", "boot.js", "chat.js", "chat_bg.wasm"] {
            std::fs::write(dir.path().join(name), format!("body:{name}")).unwrap();
        }
        let snippets_valid = dir.path().join("snippets/valid");
        std::fs::create_dir_all(&snippets_valid).unwrap();
        std::fs::write(snippets_valid.join("mod.js"), "export const ok = 1;").unwrap();

        #[cfg(unix)]
        let _outside = {
            let outside = tempfile::tempdir().unwrap();
            let secret = outside.path().join("secret.js");
            std::fs::write(&secret, "secret").unwrap();
            std::os::unix::fs::symlink(&secret, dir.path().join("snippets/escape.js")).unwrap();
            outside
        };

        let assets = WebAssets::from_dir(dir.path().to_path_buf()).unwrap();
        let app = assets.router();

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let service = TowerToHyperService::new(app.clone());
                tokio::spawn(async move {
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let post = client.post(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(post.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(
            post.headers()
                .get(header::ALLOW)
                .and_then(|v| v.to_str().ok()),
            Some("GET")
        );
        assert_eq!(post.text().await.unwrap(), "Use GET.");

        let head = client.head(format!("http://{addr}/")).send().await.unwrap();
        assert_eq!(head.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(
            head.headers()
                .get(header::ALLOW)
                .and_then(|v| v.to_str().ok()),
            Some("GET")
        );

        let missing = client
            .get(format!("http://{addr}/missing.js"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let snippet = client
            .get(format!("http://{addr}/snippets/valid/mod.js"))
            .send()
            .await
            .unwrap();
        assert_eq!(snippet.status(), StatusCode::OK);
        assert_eq!(
            snippet
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/javascript")
        );
        assert_eq!(snippet.text().await.unwrap(), "export const ok = 1;");

        #[cfg(unix)]
        {
            let escape = client
                .get(format!("http://{addr}/snippets/escape.js"))
                .send()
                .await
                .unwrap();
            assert_eq!(escape.status(), StatusCode::NOT_FOUND);
        }

        server.abort();
    }

    #[test]
    fn from_dir_rejects_missing_directory_and_incomplete_assets() {
        let dir = tempfile::tempdir().unwrap();
        assert!(WebAssets::from_dir(dir.path().join("nope")).is_err());

        std::fs::write(dir.path().join("index.html"), "hi").unwrap();
        assert!(WebAssets::from_dir(dir.path().to_path_buf()).is_err());
    }
}
