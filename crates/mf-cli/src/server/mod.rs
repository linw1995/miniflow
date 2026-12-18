//! Unified HTTP + WebSocket server hosting workflow services and chat sessions.

pub mod auth;
pub mod chat_hub;
pub mod http;
pub mod observation;
pub mod workflow_hub;

use auth::{AuthConfig, WsTicketStore};
use chat_hub::{ChatHub, ChatHubConfig, ChatHubError};
use http::{AppState, ServerBackend, build_router, serve_listeners};
use snafu::{ResultExt, Snafu, ensure};
use std::{
    fs, io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    thread::{self, JoinHandle},
};
use tokio::sync::oneshot;
use workflow_hub::{WorkflowHub, WorkflowHubConfig, WorkflowHubError};

#[derive(Debug, Snafu)]
pub enum ServerError {
    #[snafu(transparent)]
    Workflow {
        #[snafu(source(from(WorkflowHubError, Box::new)))]
        source: Box<WorkflowHubError>,
    },
    #[snafu(transparent)]
    Chat {
        #[snafu(source(from(ChatHubError, Box::new)))]
        source: Box<ChatHubError>,
    },
    #[snafu(display("invalid server configuration: {reason}"))]
    Config { reason: String },
    #[snafu(display("could not bind TCP listener on {addr}: {source}"))]
    BindTcp { addr: SocketAddr, source: io::Error },
    #[snafu(display("could not bind Unix socket at {path:?}: {source}"))]
    BindUnix { path: PathBuf, source: io::Error },
    #[snafu(display("could not start server runtime: {source}"))]
    Runtime { source: io::Error },
}

/// Network listeners to bind for a hosted server.
#[derive(Clone, Debug, Default)]
pub struct BindConfig {
    pub tcp: Option<SocketAddr>,
    pub unix: Option<PathBuf>,
}

impl BindConfig {
    /// Default private loopback TCP binding (`127.0.0.1:0`).
    pub fn ephemeral_loopback() -> Self {
        Self {
            tcp: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            unix: None,
        }
    }
}

/// Running background server handle with bound addresses and clean shutdown.
pub struct RunningServer {
    tcp_addr: Option<SocketAddr>,
    unix_path: Option<PathBuf>,
    token: Option<String>,
    backend: ServerBackend,
    shutdown: Option<oneshot::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl RunningServer {
    /// Start a hosted workflow service (`mf run <exe> --serve` / `--tui`).
    pub fn start_workflow(
        hub_config: WorkflowHubConfig,
        bind: BindConfig,
        auth: AuthConfig,
    ) -> Result<(Self, Arc<WorkflowHub>), ServerError> {
        let hub = WorkflowHub::open(hub_config)?;
        let server =
            Self::start_with_backend(ServerBackend::Workflow(Arc::clone(&hub)), bind, auth, None)?;
        Ok((server, hub))
    }

    /// Start a hosted multi-client chat service (`mf run <exe> --chat [--serve] [--web]`).
    pub fn start_chat(
        hub_config: ChatHubConfig,
        bind: BindConfig,
        auth: AuthConfig,
        extra_routes: Option<axum::Router>,
    ) -> Result<(Self, Arc<ChatHub>), ServerError> {
        let hub = ChatHub::open(hub_config)?;
        let server = Self::start_with_backend(
            ServerBackend::Chat(Arc::clone(&hub)),
            bind,
            auth,
            extra_routes,
        )?;
        Ok((server, hub))
    }

    pub(crate) fn start_with_backend(
        backend: ServerBackend,
        bind: BindConfig,
        auth: AuthConfig,
        extra_routes: Option<axum::Router>,
    ) -> Result<Self, ServerError> {
        ensure!(
            bind.tcp.is_some() || bind.unix.is_some(),
            ConfigSnafu {
                reason: "at least one TCP or Unix socket listener must be configured",
            }
        );
        if let Some(addr) = bind.tcp {
            auth.validate_for_tcp(addr)
                .map_err(|reason| ConfigSnafu { reason }.build())?;
        }

        let std_tcp = match bind.tcp {
            Some(addr) => {
                let listener = std::net::TcpListener::bind(addr).context(BindTcpSnafu { addr })?;
                listener
                    .set_nonblocking(true)
                    .context(BindTcpSnafu { addr })?;
                Some(listener)
            }
            None => None,
        };
        let tcp_addr = std_tcp
            .as_ref()
            .map(|l| l.local_addr())
            .transpose()
            .with_context(|_| BindTcpSnafu {
                addr: bind.tcp.unwrap(),
            })?;

        let std_unix = match &bind.unix {
            Some(path) => Some(bind_unix_socket(path)?),
            None => None,
        };

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .context(RuntimeSnafu)?;

        let (tokio_tcp, tokio_unix) = {
            let _entered = runtime.enter();
            let tcp = std_tcp
                .map(tokio::net::TcpListener::from_std)
                .transpose()
                .context(RuntimeSnafu)?;
            let unix = std_unix
                .map(tokio::net::UnixListener::from_std)
                .transpose()
                .context(RuntimeSnafu)?;
            (tcp, unix)
        };

        let token = auth.token().map(str::to_owned);
        let loopback_web_authority = if extra_routes.is_some()
            && matches!(auth, AuthConfig::Disabled)
            && let Some(addr) = tcp_addr
            && addr.ip().is_loopback()
        {
            Some(addr.to_string())
        } else {
            None
        };
        let state = Arc::new(AppState {
            backend: backend.clone(),
            auth,
            tickets: WsTicketStore::default(),
            loopback_web_authority,
        });
        let app = build_router(state, extra_routes);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let worker = thread::Builder::new()
            .name("mf-server".into())
            .spawn(move || {
                runtime.block_on(serve_listeners(app, tokio_tcp, tokio_unix, shutdown_rx));
            })
            .context(RuntimeSnafu)?;

        Ok(Self {
            tcp_addr,
            unix_path: bind.unix,
            token,
            backend,
            shutdown: Some(shutdown_tx),
            worker: Some(worker),
        })
    }

    pub fn tcp_addr(&self) -> Option<SocketAddr> {
        self.tcp_addr
    }

    pub fn unix_path(&self) -> Option<&Path> {
        self.unix_path.as_deref()
    }

    /// Preferred endpoint URI for connecting a local client (`http://...` or `unix://...`).
    pub fn endpoint_uri(&self) -> String {
        if let Some(addr) = self.tcp_addr {
            format!("http://{addr}")
        } else if let Some(path) = &self.unix_path {
            format!("unix://{}", path.display())
        } else {
            unreachable!("server always binds at least one listener")
        }
    }

    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.backend.shutdown();
        if let Some(path) = self.unix_path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn bind_unix_socket(path: &Path) -> Result<std::os::unix::net::UnixListener, ServerError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).context(BindUnixSnafu {
            path: path.to_path_buf(),
        })?;
    }
    if path.exists() {
        // Reject clobbering an actively listening socket; clean up only stale ones.
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(_) => {
                return ConfigSnafu {
                    reason: format!("Unix socket {} is already active", path.display()),
                }
                .fail();
            }
            Err(_) => {
                fs::remove_file(path).context(BindUnixSnafu {
                    path: path.to_path_buf(),
                })?;
            }
        }
    }
    let listener = std::os::unix::net::UnixListener::bind(path).context(BindUnixSnafu {
        path: path.to_path_buf(),
    })?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).context(BindUnixSnafu {
        path: path.to_path_buf(),
    })?;
    listener.set_nonblocking(true).context(BindUnixSnafu {
        path: path.to_path_buf(),
    })?;
    Ok(listener)
}
