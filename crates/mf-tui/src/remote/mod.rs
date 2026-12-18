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
    }
}
