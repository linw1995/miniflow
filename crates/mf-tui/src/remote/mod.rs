//! Unified remote HTTP + WebSocket client and interactive attach entry points.

pub mod client;
pub mod workflow_ui;

pub use client::{
    ConnectionState, HttpClient, RemoteConfig, RemoteEndpoint, RemoteError, RemoteEvent,
    WsClientHandle,
};
pub use workflow_ui::{RemoteWorkflowError, run_remote_workflow};

use mf_protocol::ServerMode;
use snafu::{ResultExt, Snafu};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachMode {
    /// TUI owns an embedded local server and shuts it down on exit.
    LocalEmbedded,
    /// TUI is attached to an independently running server; exiting detaches without cancelling work.
    RemoteAttach,
}

#[derive(Clone, Debug, Default)]
pub struct AttachOptions {
    pub session_id: Option<String>,
    pub run_id: Option<String>,
}

#[derive(Debug, Snafu)]
pub enum AttachError {
    #[snafu(transparent)]
    Remote { source: RemoteError },
    #[snafu(transparent)]
    Workflow { source: RemoteWorkflowError },
    #[snafu(transparent)]
    Chat { source: crate::chat::ChatRunError },
    #[snafu(display("remote chat attach is not yet enabled"))]
    ChatUnsupported,
    #[snafu(display(
        "remote TUI attachment to multi-flow servers is not yet supported; use the HTTP/WebSocket API or single-flow `mf run --serve`"
    ))]
    MultiFlowUnsupported,
}

/// Handshake with a running `mf` server and launch the matching TUI surface (`workflow` or `chat`).
pub fn attach(config: RemoteConfig, options: AttachOptions) -> Result<u8, AttachError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context(client::RuntimeSnafu)?;
    let http = HttpClient::new(config.endpoint.clone(), config.token.clone())?;
    let server = runtime.block_on(http.server_info())?;
    drop(runtime);

    match server.mode {
        ServerMode::Workflow => Ok(run_remote_workflow(
            config,
            server,
            AttachMode::RemoteAttach,
            options.run_id,
        )?),
        ServerMode::Chat => Ok(crate::chat::run_remote_chat(
            config,
            server,
            AttachMode::RemoteAttach,
            options.session_id,
        )?),
        ServerMode::MultiFlow => MultiFlowUnsupportedSnafu.fail(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mf_protocol::{PROTOCOL_VERSION, ServerInfo};
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    fn spawn_json_server(status: u16, body: String) -> (RemoteEndpoint, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let mut total = 0;
                while total < buf.len() {
                    match stream.read(&mut buf[total..]) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            total += n;
                            if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                let response = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        let endpoint = RemoteEndpoint::parse(&format!("http://{addr}")).unwrap();
        (endpoint, handle)
    }

    fn server_info_json(mode: ServerMode, protocol_version: u32) -> String {
        serde_json::to_string(&ServerInfo {
            protocol_version,
            mode,
            workflow_name: "demo".into(),
            workflow_id: "wf-1".into(),
            description: serde_json::json!({}),
            workflow: None,
            chat: None,
            flows: None,
        })
        .unwrap()
    }

    #[test]
    fn attach_reports_connection_and_protocol_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = listener.local_addr().unwrap();
        drop(listener);

        let err = attach(
            RemoteConfig {
                endpoint: RemoteEndpoint::parse(&format!("http://{closed_addr}")).unwrap(),
                token: None,
                observe: true,
            },
            AttachOptions::default(),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            AttachError::Remote {
                source: RemoteError::Http { .. }
            }
        ));

        let (endpoint, handle) = spawn_json_server(
            200,
            server_info_json(ServerMode::Workflow, PROTOCOL_VERSION + 1),
        );
        let err = attach(
            RemoteConfig {
                endpoint,
                token: Some("tok".into()),
                observe: true,
            },
            AttachOptions::default(),
        )
        .unwrap_err();
        handle.join().unwrap();
        assert!(matches!(
            err,
            AttachError::Remote {
                source: RemoteError::ProtocolMismatch { .. }
            }
        ));
    }

    #[test]
    fn attach_routes_workflow_and_chat_modes() {
        let (endpoint, handle) = spawn_json_server(
            200,
            server_info_json(ServerMode::Workflow, PROTOCOL_VERSION),
        );
        let err = attach(
            RemoteConfig {
                endpoint,
                token: None,
                observe: true,
            },
            AttachOptions {
                run_id: Some("run-1".into()),
                session_id: None,
            },
        )
        .unwrap_err();
        handle.join().unwrap();
        assert!(matches!(err, AttachError::Workflow { .. }));

        let (endpoint, handle) =
            spawn_json_server(200, server_info_json(ServerMode::Chat, PROTOCOL_VERSION));
        let err = attach(
            RemoteConfig {
                endpoint,
                token: None,
                observe: false,
            },
            AttachOptions {
                run_id: None,
                session_id: Some("sess-1".into()),
            },
        )
        .unwrap_err();
        handle.join().unwrap();
        assert!(matches!(err, AttachError::Chat { .. }));

        let (endpoint, handle) = spawn_json_server(
            200,
            server_info_json(ServerMode::MultiFlow, PROTOCOL_VERSION),
        );
        let err = attach(
            RemoteConfig {
                endpoint,
                token: None,
                observe: false,
            },
            AttachOptions::default(),
        )
        .unwrap_err();
        handle.join().unwrap();
        assert!(matches!(err, AttachError::MultiFlowUnsupported));
    }
}
