//! Unified HTTP + WebSocket server hosting workflow services and chat sessions.

pub mod actor_hub;
pub mod auth;
pub mod chat_hub;
pub mod http;
pub mod multi_flow_hub;
pub mod observation;
mod observation_schema;
pub mod observation_store;
pub mod schedule_expr;
pub mod scheduler;
pub mod workflow_hub;

use auth::{AuthConfig, WsTicketStore};
use chat_hub::{ChatHub, ChatHubConfig, ChatHubError};
use http::{AppState, ServerBackend, build_router, serve_listeners};
use multi_flow_hub::{MultiFlowHub, MultiFlowHubConfig, MultiFlowHubError};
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
    #[snafu(transparent)]
    MultiFlow {
        #[snafu(source(from(MultiFlowHubError, Box::new)))]
        source: Box<MultiFlowHubError>,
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
        mut hub_config: WorkflowHubConfig,
        bind: BindConfig,
        auth: AuthConfig,
    ) -> Result<(Self, Arc<WorkflowHub>), ServerError> {
        if hub_config.actor_hub.is_none() {
            hub_config.actor_hub = Some(Arc::new(actor_hub::ActorHub::new()));
        }
        let hub = WorkflowHub::open(hub_config)?;
        let server =
            Self::start_with_backend(ServerBackend::workflow(Arc::clone(&hub)), bind, auth, None)?;
        if let Err(err) = hub.start_autostart() {
            server.shutdown();
            return Err(err.into());
        }
        Ok((server, hub))
    }

    /// Start a hosted multi-client chat service (`mf run <exe> --chat [--serve] [--web]`).
    pub fn start_chat(
        mut hub_config: ChatHubConfig,
        bind: BindConfig,
        auth: AuthConfig,
        extra_routes: Option<axum::Router>,
    ) -> Result<(Self, Arc<ChatHub>), ServerError> {
        if hub_config.actor_hub.is_none() {
            hub_config.actor_hub = Some(Arc::new(actor_hub::ActorHub::new()));
        }
        let hub = ChatHub::open(hub_config)?;
        let server = Self::start_with_backend(
            ServerBackend::chat(Arc::clone(&hub)),
            bind,
            auth,
            extra_routes,
        )?;
        Ok((server, hub))
    }

    /// Start a unified multi-flow server (`mf serve`) hosting mixed workflow and chat flows.
    pub fn start_multi_flow(
        hub_config: MultiFlowHubConfig,
        bind: BindConfig,
        auth: AuthConfig,
    ) -> Result<(Self, Arc<MultiFlowHub>), ServerError> {
        let hub = MultiFlowHub::open(hub_config)?;
        let server = Self::start_with_backend(
            ServerBackend::multi_flow(Arc::clone(&hub)),
            bind,
            auth,
            None,
        )?;
        if let Err(err) = hub.start_autostart_flows() {
            server.shutdown();
            return Err(err.into());
        }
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

        let (std_tcp, tcp_addr) = match bind.tcp {
            Some(addr) => {
                let listener = std::net::TcpListener::bind(addr).context(BindTcpSnafu { addr })?;
                listener
                    .set_nonblocking(true)
                    .context(BindTcpSnafu { addr })?;
                let local = listener.local_addr().context(BindTcpSnafu { addr })?;
                (Some(listener), Some(local))
            }
            None => (None, None),
        };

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

#[cfg(test)]
mod tests {
    use super::*;
    use mf_runtime::{CompiledGraph, ValueType, WorkflowManifest};
    use mf_tui::{chat::ChatOptions, run::RunOptions};
    use serde_json::json;
    use std::os::unix::net::UnixListener;

    fn elf_with_manifest(payload: &[u8]) -> Vec<u8> {
        let names = b"\0.shstrtab\0.mf_manifest\0";
        let count = 3usize;
        let table_end = 64 + count * 64;
        let payload_offset = table_end + names.len();
        let mut bytes = vec![0u8; payload_offset + payload.len()];
        bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        bytes[16..18].copy_from_slice(&2u16.to_le_bytes());
        bytes[18..20].copy_from_slice(&62u16.to_le_bytes());
        bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
        bytes[40..48].copy_from_slice(&64u64.to_le_bytes());
        bytes[52..54].copy_from_slice(&64u16.to_le_bytes());
        bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
        bytes[58..60].copy_from_slice(&64u16.to_le_bytes());
        bytes[60..62].copy_from_slice(&(count as u16).to_le_bytes());
        bytes[62..64].copy_from_slice(&1u16.to_le_bytes());
        bytes[128..132].copy_from_slice(&1u32.to_le_bytes());
        bytes[132..136].copy_from_slice(&3u32.to_le_bytes());
        bytes[152..160].copy_from_slice(&(table_end as u64).to_le_bytes());
        bytes[160..168].copy_from_slice(&(names.len() as u64).to_le_bytes());
        bytes[192..196].copy_from_slice(&11u32.to_le_bytes());
        bytes[196..200].copy_from_slice(&1u32.to_le_bytes());
        bytes[216..224].copy_from_slice(&(payload_offset as u64).to_le_bytes());
        bytes[224..232].copy_from_slice(&(payload.len() as u64).to_le_bytes());
        bytes[table_end..payload_offset].copy_from_slice(names);
        bytes[payload_offset..].copy_from_slice(payload);
        bytes
    }

    fn write_workflow_elf(path: &Path) {
        let manifest = WorkflowManifest::from_graph(
            &CompiledGraph {
                definition: serde_json::from_value(json!({
                    "version": "2026-10-03",
                    "dependencies": {},
                    "nodes": [{"id": "params", "kind": "test.params"}]
                }))
                .unwrap(),
                execution_order: vec!["params".into()],
                relations: Default::default(),
                children: Default::default(),
            },
            serde_json::from_value(json!({
                "inputs": { "params": {} },
                "stdin": {}
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(path, elf_with_manifest(&manifest.to_bytes().unwrap())).unwrap();
    }

    fn write_chat_elf(path: &Path) {
        let manifest = WorkflowManifest::from_graph(
            &CompiledGraph {
                definition: serde_json::from_value(json!({
                    "version": "2026-10-03",
                    "dependencies": {},
                    "nodes": [{"id": "start", "kind": "builtin.llm", "config": {"model": "fixture"}}],
                    "outputs": [{"name": "append", "node": "start", "port": "append"}]
                }))
                .unwrap(),
                execution_order: vec!["start".into()],
                relations: Default::default(),
                children: Default::default(),
            },
            serde_json::from_value(json!({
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
            .unwrap(),
        )
        .unwrap();
        fs::write(path, elf_with_manifest(&manifest.to_bytes().unwrap())).unwrap();
    }

    #[test]
    fn bind_unix_socket_handles_nested_dirs_stale_files_active_listeners_and_errors() {
        let dir = tempfile::tempdir().unwrap();

        // Creates nested parent directories and enforces 0600 permissions.
        let nested = dir.path().join("a/b/server.sock");
        let listener = bind_unix_socket(&nested).unwrap();
        let mode = fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Refuses to clobber an active Unix listener.
        let err = bind_unix_socket(&nested).unwrap_err();
        assert!(
            matches!(err, ServerError::Config { ref reason } if reason.contains("already active"))
        );
        drop(listener);

        // Removes a stale socket file left behind after the listener closed.
        let rebound = bind_unix_socket(&nested).unwrap();
        drop(rebound);
        let _ = fs::remove_file(&nested);

        // Fails cleanly when parent path is a regular file.
        let blocker = dir.path().join("not-a-dir");
        fs::write(&blocker, "file").unwrap();
        let invalid = blocker.join("child.sock");
        assert!(matches!(
            bind_unix_socket(&invalid),
            Err(ServerError::BindUnix { .. })
        ));

        // Also rejects binding when a stale socket exists as a non-listening listener path.
        let stale = dir.path().join("stale.sock");
        let temp_listener = UnixListener::bind(&stale).unwrap();
        drop(temp_listener);
        assert!(stale.exists());
        let replaced = bind_unix_socket(&stale).unwrap();
        drop(replaced);
    }

    #[test]
    fn start_chat_validates_bind_config_and_serves_loopback_with_extra_routes() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("chat.elf");
        write_chat_elf(&exe);

        let config = ChatHubConfig::new(
            exe.clone(),
            ChatOptions {
                database_path: dir.path().join("chat-err.sqlite"),
                profile: "default".into(),
                run: RunOptions::default(),
            },
        );
        let err =
            RunningServer::start_chat(config, BindConfig::default(), AuthConfig::Disabled, None)
                .err()
                .expect("empty bind config must fail");
        assert!(matches!(err, ServerError::Config { .. }));

        let config = ChatHubConfig::new(
            exe,
            ChatOptions {
                database_path: dir.path().join("chat-ok.sqlite"),
                profile: "default".into(),
                run: RunOptions::default(),
            },
        );
        let (server, _hub) = RunningServer::start_chat(
            config,
            BindConfig::ephemeral_loopback(),
            AuthConfig::Disabled,
            Some(axum::Router::new()),
        )
        .unwrap();
        assert!(server.tcp_addr().is_some());
        assert!(server.unix_path().is_none());
        assert!(server.token().is_none());
        assert!(server.endpoint_uri().starts_with("http://127.0.0.1:"));
        server.shutdown();
    }

    #[test]
    fn start_workflow_supports_unix_socket_accessors_and_rejects_unauthenticated_public_tcp() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("wf.elf");
        write_workflow_elf(&exe);

        let bad_bind = BindConfig {
            tcp: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)),
            unix: None,
        };
        let err = RunningServer::start_workflow(
            WorkflowHubConfig::new(exe.clone(), RunOptions::default()),
            bad_bind,
            AuthConfig::Disabled,
        )
        .err()
        .expect("unauthenticated non-loopback TCP must fail");
        assert!(matches!(err, ServerError::Config { .. }));

        let sock = dir.path().join("wf.sock");
        let (server, _hub) = RunningServer::start_workflow(
            WorkflowHubConfig::new(exe, RunOptions::default()),
            BindConfig {
                tcp: None,
                unix: Some(sock.clone()),
            },
            AuthConfig::Token("unit-test-token".into()),
        )
        .unwrap();
        assert!(server.tcp_addr().is_none());
        assert_eq!(server.unix_path(), Some(sock.as_path()));
        assert_eq!(server.token(), Some("unit-test-token"));
        assert_eq!(server.endpoint_uri(), format!("unix://{}", sock.display()));
        drop(server);
        assert!(
            !sock.exists(),
            "dropping RunningServer cleans up unix socket"
        );
    }

    #[test]
    fn start_workflow_and_multi_flow_shut_down_cleanly_when_autostart_launch_fails() {
        use mf_protocol::{flows::FlowKind, workflow::RestartPolicy};
        use multi_flow_hub::InitialFlowSpec;

        let dir = tempfile::tempdir().unwrap();
        let non_exec = dir.path().join("non-exec-wf");
        write_workflow_elf(&non_exec);
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o600)).unwrap();

        let wf_sock = dir.path().join("fail-wf.sock");
        let mut wf_cfg = WorkflowHubConfig::new(non_exec.clone(), RunOptions::default());
        wf_cfg.autostart = true;
        wf_cfg.restart_policy = RestartPolicy::OnFailure;
        let wf_err = RunningServer::start_workflow(
            wf_cfg,
            BindConfig {
                tcp: None,
                unix: Some(wf_sock.clone()),
            },
            AuthConfig::Disabled,
        )
        .err()
        .expect("non-executable autostart workflow must fail");
        assert!(matches!(wf_err, ServerError::Workflow { .. }));
        assert!(!wf_sock.exists(), "failed autostart must clean up socket");

        let mf_sock = dir.path().join("fail-mf.sock");
        let mf_cfg = MultiFlowHubConfig {
            initial_flows: vec![InitialFlowSpec {
                name: "bad-cli".into(),
                kind: FlowKind::Workflow,
                executable: non_exec,
                run_options: RunOptions::default(),
                chat_db: None,
                chat_profile: None,
                max_concurrent_runs: None,
                max_active_sessions: None,
                autostart: true,
                restart_policy: RestartPolicy::OnFailure,
            }],
            ..Default::default()
        };
        let mf_err = RunningServer::start_multi_flow(
            mf_cfg,
            BindConfig {
                tcp: None,
                unix: Some(mf_sock.clone()),
            },
            AuthConfig::Disabled,
        )
        .err()
        .expect("non-executable CLI autostart flow must fail");
        assert!(matches!(mf_err, ServerError::MultiFlow { .. }));
        assert!(!mf_sock.exists(), "failed autostart must clean up socket");
    }
}
