//! Unified remote HTTP + WebSocket client and interactive attach entry points.

pub mod client;
pub mod multi_flow_ui;
pub mod schedules_ui;
pub mod workflow_ui;

pub use client::{
    ConnectionState, HttpClient, RemoteConfig, RemoteEndpoint, RemoteError, RemoteEvent,
    WsClientHandle, flow_to_server_info,
};
pub use multi_flow_ui::{MultiFlowAction, RemoteMultiFlowError, run_multi_flow_dashboard};
pub use workflow_ui::{
    RemoteWorkflowError, RemoteWorkflowOutcome, run_remote_workflow, run_remote_workflow_flow,
};

use mf_protocol::{ServerInfo, ServerMode, flows::FlowKind};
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
    pub flow: Option<String>,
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
    #[snafu(transparent)]
    MultiFlow { source: RemoteMultiFlowError },
    #[snafu(display("remote chat attach is not yet enabled"))]
    ChatUnsupported,
    #[snafu(display(
        "--flow is only supported when attaching to a multi-flow server (server mode is {mode:?})"
    ))]
    FlowOptionUnsupported { mode: ServerMode },
    #[snafu(display("flow `{name}` is not registered on this server"))]
    FlowNotFound { name: String },
    #[snafu(display(
        "flow `{name}` is a {actual:?} flow, but {flag} requires a {expected:?} flow"
    ))]
    FlowKindMismatch {
        name: String,
        expected: FlowKind,
        actual: FlowKind,
        flag: &'static str,
    },
    #[snafu(display("run `{run_id}` has no associated registered workflow flow"))]
    RunFlowUnknown { run_id: String },
    #[snafu(display("session `{session_id}` has no associated registered chat flow"))]
    SessionFlowUnknown { session_id: String },
}

fn fetch_server_info(config: &RemoteConfig) -> Result<ServerInfo, RemoteError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context(client::RuntimeSnafu)?;
    let http = HttpClient::new(config.endpoint.clone(), config.token.clone())?;
    runtime.block_on(http.server_info())
}

fn resolve_multi_flow_initial(
    runtime: &tokio::runtime::Runtime,
    http: &HttpClient,
    server: &ServerInfo,
    options: AttachOptions,
) -> Result<Option<MultiFlowAction>, AttachError> {
    let flows = server.flows.as_deref().unwrap_or(&[]);
    if let Some(name) = options.flow {
        let flow = flows
            .iter()
            .find(|f| f.name == name)
            .cloned()
            .ok_or_else(|| FlowNotFoundSnafu { name: name.clone() }.build())?;
        return match flow.kind {
            FlowKind::Workflow => {
                if options.session_id.is_some() {
                    return FlowKindMismatchSnafu {
                        name,
                        expected: FlowKind::Chat,
                        actual: FlowKind::Workflow,
                        flag: "--session",
                    }
                    .fail();
                }
                Ok(Some(MultiFlowAction::OpenWorkflow {
                    flow: Box::new(flow),
                    run_id: options.run_id,
                }))
            }
            FlowKind::Chat => {
                if options.run_id.is_some() {
                    return FlowKindMismatchSnafu {
                        name,
                        expected: FlowKind::Workflow,
                        actual: FlowKind::Chat,
                        flag: "--run",
                    }
                    .fail();
                }
                Ok(Some(MultiFlowAction::OpenChat {
                    flow: Box::new(flow),
                    session_id: options.session_id,
                }))
            }
        };
    }

    if let Some(run_id) = options.run_id {
        let summary = runtime.block_on(http.get_run(&run_id))?;
        let flow_name = summary.flow.ok_or_else(|| {
            RunFlowUnknownSnafu {
                run_id: run_id.clone(),
            }
            .build()
        })?;
        let flow = flows
            .iter()
            .find(|f| f.name == flow_name && f.kind == FlowKind::Workflow)
            .cloned()
            .ok_or_else(|| FlowNotFoundSnafu { name: flow_name }.build())?;
        return Ok(Some(MultiFlowAction::OpenWorkflow {
            flow: Box::new(flow),
            run_id: Some(run_id),
        }));
    }

    if let Some(session_id) = options.session_id {
        let snap = runtime.block_on(http.session_state(&session_id))?;
        let flow_name = snap.flow.ok_or_else(|| {
            SessionFlowUnknownSnafu {
                session_id: session_id.clone(),
            }
            .build()
        })?;
        let flow = flows
            .iter()
            .find(|f| f.name == flow_name && f.kind == FlowKind::Chat)
            .cloned()
            .ok_or_else(|| FlowNotFoundSnafu { name: flow_name }.build())?;
        return Ok(Some(MultiFlowAction::OpenChat {
            flow: Box::new(flow),
            session_id: Some(session_id),
        }));
    }

    Ok(None)
}

/// Handshake with a running `mf` server and launch the matching TUI surface (`workflow`, `chat`,
/// or `multi-flow`).
pub fn attach(config: RemoteConfig, options: AttachOptions) -> Result<u8, AttachError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context(client::RuntimeSnafu)?;
    let http = HttpClient::new(config.endpoint.clone(), config.token.clone())?;
    let server = runtime.block_on(http.server_info())?;

    match server.mode {
        ServerMode::Workflow => {
            drop(runtime);
            if options.flow.is_some() {
                return FlowOptionUnsupportedSnafu { mode: server.mode }.fail();
            }
            Ok(run_remote_workflow(
                config,
                server,
                AttachMode::RemoteAttach,
                options.run_id,
            )?)
        }
        ServerMode::Chat => {
            drop(runtime);
            if options.flow.is_some() {
                return FlowOptionUnsupportedSnafu { mode: server.mode }.fail();
            }
            Ok(crate::chat::run_remote_chat(
                config,
                server,
                AttachMode::RemoteAttach,
                options.session_id,
            )?)
        }
        ServerMode::MultiFlow => {
            let mut next_action = resolve_multi_flow_initial(&runtime, &http, &server, options)?;
            drop(runtime);
            let mut current_server = server;
            loop {
                let action = match next_action.take() {
                    Some(action) => action,
                    None => run_multi_flow_dashboard(config.clone(), current_server.clone())?,
                };
                match action {
                    MultiFlowAction::Detach => return Ok(0),
                    MultiFlowAction::OpenWorkflow { flow, run_id } => {
                        match run_remote_workflow_flow(
                            config.clone(),
                            &flow,
                            AttachMode::RemoteAttach,
                            run_id,
                        )? {
                            RemoteWorkflowOutcome::Detach(code) => return Ok(code),
                            RemoteWorkflowOutcome::SwitchFlow => {
                                if let Ok(refreshed) = fetch_server_info(&config) {
                                    current_server = refreshed;
                                }
                            }
                        }
                    }
                    MultiFlowAction::OpenChat { flow, session_id } => {
                        match crate::chat::run_remote_chat_flow(
                            config.clone(),
                            &flow,
                            AttachMode::RemoteAttach,
                            session_id,
                        )? {
                            crate::chat::RemoteChatOutcome::Detach(code) => return Ok(code),
                            crate::chat::RemoteChatOutcome::SwitchFlow => {
                                if let Ok(refreshed) = fetch_server_info(&config) {
                                    current_server = refreshed;
                                }
                            }
                        }
                    }
                }
            }
        }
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
    fn attach_routes_workflow_chat_and_multi_flow_modes() {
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
                flow: None,
                run_id: Some("run-1".into()),
                session_id: None,
            },
        )
        .unwrap_err();
        handle.join().unwrap();
        assert!(matches!(err, AttachError::Workflow { .. }));

        // --flow is rejected on single-flow servers.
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
                flow: Some("alpha".into()),
                run_id: None,
                session_id: None,
            },
        )
        .unwrap_err();
        handle.join().unwrap();
        assert!(matches!(
            err,
            AttachError::FlowOptionUnsupported {
                mode: ServerMode::Workflow
            }
        ));

        let (endpoint, handle) =
            spawn_json_server(200, server_info_json(ServerMode::Chat, PROTOCOL_VERSION));
        let err = attach(
            RemoteConfig {
                endpoint,
                token: None,
                observe: false,
            },
            AttachOptions {
                flow: None,
                run_id: None,
                session_id: Some("sess-1".into()),
            },
        )
        .unwrap_err();
        handle.join().unwrap();
        assert!(matches!(err, AttachError::Chat { .. }));

        let (endpoint, handle) =
            spawn_json_server(200, server_info_json(ServerMode::Chat, PROTOCOL_VERSION));
        let err = attach(
            RemoteConfig {
                endpoint,
                token: None,
                observe: false,
            },
            AttachOptions {
                flow: Some("assistant".into()),
                run_id: None,
                session_id: None,
            },
        )
        .unwrap_err();
        handle.join().unwrap();
        assert!(matches!(
            err,
            AttachError::FlowOptionUnsupported {
                mode: ServerMode::Chat
            }
        ));

        // MultiFlow with no flags routes into the multi-flow dashboard (which requires a TTY).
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
        assert!(matches!(
            err,
            AttachError::MultiFlow {
                source: RemoteMultiFlowError::TerminalRequired
            }
        ));
    }

    #[test]
    fn resolve_multi_flow_initial_handles_flow_run_session_and_errors() {
        use mf_protocol::{
            chat::{
                ChatServerInfo, LivePreviewSnapshot, SessionInfo, SessionPhase, SessionSnapshot,
            },
            flows::FlowInfo,
            workflow::{RestartPolicy, RunState, RunSummary, WorkflowServerInfo},
        };
        use std::collections::BTreeMap;

        let wf_flow = FlowInfo {
            name: "alpha".into(),
            kind: FlowKind::Workflow,
            executable: "/tmp/alpha".into(),
            definition: None,
            workflow_id: "wf-a".into(),
            description: serde_json::json!({}),
            workflow: Some(WorkflowServerInfo {
                input_schema: serde_json::json!({}),
                configured_ports: vec![],
                max_concurrent_runs: 2,
                streaming: false,
                autostart: false,
                restart_policy: RestartPolicy::Never,
            }),
            chat: None,
            registered_at_ms: 1,
        };
        let chat_flow = FlowInfo {
            name: "assistant".into(),
            kind: FlowKind::Chat,
            executable: "/tmp/assistant".into(),
            definition: None,
            workflow_id: "wf-c".into(),
            description: serde_json::json!({}),
            workflow: None,
            chat: Some(ChatServerInfo {
                profile: "assistant".into(),
                supports_steering: true,
                supports_tool_confirmation: false,
                supports_model_selection: false,
                active_model: Some("gpt-test".into()),
                active_context_window: None,
                loading_default_model: false,
            }),
            registered_at_ms: 2,
        };
        let server = ServerInfo {
            protocol_version: PROTOCOL_VERSION,
            mode: ServerMode::MultiFlow,
            workflow_name: "miniflow-server".into(),
            workflow_id: String::new(),
            description: serde_json::Value::Null,
            workflow: None,
            chat: None,
            flows: Some(vec![wf_flow.clone(), chat_flow.clone()]),
        };

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dummy_http =
            HttpClient::new(RemoteEndpoint::parse("http://127.0.0.1:1").unwrap(), None).unwrap();

        // Direct --flow workflow.
        let action = resolve_multi_flow_initial(
            &runtime,
            &dummy_http,
            &server,
            AttachOptions {
                flow: Some("alpha".into()),
                run_id: Some("r1".into()),
                session_id: None,
            },
        )
        .unwrap();
        assert!(matches!(
            action,
            Some(MultiFlowAction::OpenWorkflow { ref flow, run_id: Some(ref r) })
                if flow.name == "alpha" && r == "r1"
        ));

        // Direct --flow chat.
        let action = resolve_multi_flow_initial(
            &runtime,
            &dummy_http,
            &server,
            AttachOptions {
                flow: Some("assistant".into()),
                run_id: None,
                session_id: Some("s1".into()),
            },
        )
        .unwrap();
        assert!(matches!(
            action,
            Some(MultiFlowAction::OpenChat { ref flow, session_id: Some(ref s) })
                if flow.name == "assistant" && s == "s1"
        ));

        // Unknown flow.
        let err = resolve_multi_flow_initial(
            &runtime,
            &dummy_http,
            &server,
            AttachOptions {
                flow: Some("missing".into()),
                run_id: None,
                session_id: None,
            },
        )
        .unwrap_err();
        assert!(matches!(err, AttachError::FlowNotFound { ref name } if name == "missing"));

        // Kind mismatch: workflow flow with --session.
        let err = resolve_multi_flow_initial(
            &runtime,
            &dummy_http,
            &server,
            AttachOptions {
                flow: Some("alpha".into()),
                run_id: None,
                session_id: Some("s1".into()),
            },
        )
        .unwrap_err();
        assert!(matches!(
            err,
            AttachError::FlowKindMismatch {
                expected: FlowKind::Chat,
                actual: FlowKind::Workflow,
                ..
            }
        ));

        // Kind mismatch: chat flow with --run.
        let err = resolve_multi_flow_initial(
            &runtime,
            &dummy_http,
            &server,
            AttachOptions {
                flow: Some("assistant".into()),
                run_id: Some("r1".into()),
                session_id: None,
            },
        )
        .unwrap_err();
        assert!(matches!(
            err,
            AttachError::FlowKindMismatch {
                expected: FlowKind::Workflow,
                actual: FlowKind::Chat,
                ..
            }
        ));

        // Resolve --run via GET /api/v1/runs/{run_id}.
        let run_body = serde_json::to_string(&RunSummary {
            run_id: "r-lookup".into(),
            flow: Some("alpha".into()),
            workflow_id: "wf-a".into(),
            state: RunState::Running,
            created_at_ms: 1,
            finished_at_ms: None,
            elapsed_ms: 5,
            exit_code: None,
            signal: None,
            inputs: vec![],
            error: None,
            capture_error: None,
        })
        .unwrap();
        let (endpoint, handle) = spawn_json_server(200, run_body);
        let http = HttpClient::new(endpoint, None).unwrap();
        let action = resolve_multi_flow_initial(
            &runtime,
            &http,
            &server,
            AttachOptions {
                flow: None,
                run_id: Some("r-lookup".into()),
                session_id: None,
            },
        )
        .unwrap();
        handle.join().unwrap();
        assert!(matches!(
            action,
            Some(MultiFlowAction::OpenWorkflow { ref flow, run_id: Some(ref r) })
                if flow.name == "alpha" && r == "r-lookup"
        ));

        // Resolve --session via GET /api/v1/sessions/{id}/state.
        let snap_body = serde_json::to_string(&SessionSnapshot {
            session: SessionInfo {
                id: "s-lookup".into(),
                profile: "assistant".into(),
                title: "hi".into(),
                title_source: "user".into(),
                title_revision: 1,
                system: None,
                archived: false,
                created_at: 1,
                updated_at: 1,
                next_sequence: 1,
                context_revision: 1,
            },
            flow: Some("assistant".into()),
            revision: 1,
            event_seq: 1,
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
        })
        .unwrap();
        let (endpoint, handle) = spawn_json_server(200, snap_body);
        let http = HttpClient::new(endpoint, None).unwrap();
        let action = resolve_multi_flow_initial(
            &runtime,
            &http,
            &server,
            AttachOptions {
                flow: None,
                run_id: None,
                session_id: Some("s-lookup".into()),
            },
        )
        .unwrap();
        handle.join().unwrap();
        assert!(matches!(
            action,
            Some(MultiFlowAction::OpenChat { ref flow, session_id: Some(ref s) })
                if flow.name == "assistant" && s == "s-lookup"
        ));

        // --run with missing flow attribution returns RunFlowUnknown.
        let run_no_flow = serde_json::to_string(&RunSummary {
            run_id: "r-noflow".into(),
            flow: None,
            workflow_id: "wf-a".into(),
            state: RunState::Running,
            created_at_ms: 1,
            finished_at_ms: None,
            elapsed_ms: 5,
            exit_code: None,
            signal: None,
            inputs: vec![],
            error: None,
            capture_error: None,
        })
        .unwrap();
        let (endpoint, handle) = spawn_json_server(200, run_no_flow);
        let http = HttpClient::new(endpoint, None).unwrap();
        let err = resolve_multi_flow_initial(
            &runtime,
            &http,
            &server,
            AttachOptions {
                flow: None,
                run_id: Some("r-noflow".into()),
                session_id: None,
            },
        )
        .unwrap_err();
        handle.join().unwrap();
        assert!(matches!(err, AttachError::RunFlowUnknown { ref run_id } if run_id == "r-noflow"));

        // --session with missing flow attribution returns SessionFlowUnknown.
        let snap_no_flow = serde_json::to_string(&SessionSnapshot {
            session: SessionInfo {
                id: "s-noflow".into(),
                profile: "assistant".into(),
                title: "hi".into(),
                title_source: "user".into(),
                title_revision: 1,
                system: None,
                archived: false,
                created_at: 1,
                updated_at: 1,
                next_sequence: 1,
                context_revision: 1,
            },
            flow: None,
            revision: 1,
            event_seq: 1,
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
        })
        .unwrap();
        let (endpoint, handle) = spawn_json_server(200, snap_no_flow);
        let http = HttpClient::new(endpoint, None).unwrap();
        let err = resolve_multi_flow_initial(
            &runtime,
            &http,
            &server,
            AttachOptions {
                flow: None,
                run_id: None,
                session_id: Some("s-noflow".into()),
            },
        )
        .unwrap_err();
        handle.join().unwrap();
        assert!(matches!(
            err,
            AttachError::SessionFlowUnknown { ref session_id } if session_id == "s-noflow"
        ));
    }
}
