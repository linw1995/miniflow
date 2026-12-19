#![cfg(unix)]

#[path = "support/runner_fixture.rs"]
mod runner_fixture;

use mf_cli::server::{
    BindConfig, RunningServer, auth::AuthConfig, workflow_hub::WorkflowHubConfig,
};
use mf_protocol::{
    ErrorCode, GlobalEvent, ObservationFrameKind, ObservationTarget, ServerMode, WsServerMessage,
    workflow::{RunEvent, RunState, StartRunRequest},
};
use mf_runtime::{CompiledGraph, WorkflowManifest};
use mf_telemetry::{description::WorkflowDescription, identity::RunId};
use mf_tui::{
    receiver::ObservationReader,
    remote::{HttpClient, RemoteEndpoint, RemoteError, RemoteEvent, WsClientHandle},
    run::RunOptions,
};
use serde_json::json;
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    os::unix::fs::PermissionsExt,
    path::Path,
    time::{Duration, Instant},
};

fn write_echo_runner(path: &Path) {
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
            "inputs": {
                "params": {
                    "message": { "type": "string", "required": true },
                    "api_key": { "type": "string", "required": false, "binding": { "secret": true } }
                }
            },
            "stdin": {}
        }))
        .unwrap(),
    )
    .unwrap();
    runner_fixture::write(
        path,
        Some(&manifest.to_bytes().unwrap()),
        r#"
python3 - "$@" <<'PY'
import json, os, sys
args = sys.argv[1:]
data = {}
for i, a in enumerate(args):
    if a == "--inputs-file" and i + 1 < len(args):
        with open(args[i + 1], "r", encoding="utf-8") as f:
            data = json.load(f)
msg = data.get("params.message", "")
print(json.dumps({"echo": msg, "has_key": "params.api_key" in data}))
print(f"stderr-msg:{msg}", file=sys.stderr)
PY
"#,
    );
}

#[test]
fn workflow_server_tcp_auth_redacts_secrets_runs_and_streams_events() {
    let root = tempfile::tempdir().unwrap();
    let runner = root.path().join("echo-runner");
    write_echo_runner(&runner);

    let config = WorkflowHubConfig::new(
        runner,
        RunOptions {
            arguments: vec!["--params.api_key".into(), "super-secret-value".into()],
            ..Default::default()
        },
    );
    let auth = AuthConfig::generate();
    let token = auth.token().unwrap().to_owned();
    let (server, _hub) =
        RunningServer::start_workflow(config, BindConfig::ephemeral_loopback(), auth).unwrap();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    let endpoint = RemoteEndpoint::parse(&server.endpoint_uri()).unwrap();

    // Unauthenticated client receives 401 Unauthorized on /api/v1/server, but /health stays open.
    let unauth = HttpClient::new(endpoint.clone(), None).unwrap();
    let health = runtime.block_on(unauth.health()).unwrap();
    assert_eq!(health.mode, ServerMode::Workflow);
    let err = runtime.block_on(unauth.server_info()).unwrap_err();
    assert!(matches!(
        err,
        RemoteError::Api {
            code: ErrorCode::Unauthorized,
            ..
        }
    ));

    // Authenticated client sees redacted secret port (value == None, secret == true).
    let client = HttpClient::new(endpoint.clone(), Some(token.clone())).unwrap();
    let info = runtime.block_on(client.server_info()).unwrap();
    assert_eq!(info.mode, ServerMode::Workflow);
    let wf = info.workflow.as_ref().unwrap();
    let secret_port = wf
        .configured_ports
        .iter()
        .find(|p| p.name == "params.api_key")
        .expect("secret port listed as configured");
    assert!(secret_port.secret);
    assert!(
        secret_port.value.is_none(),
        "secret value must never be exposed over the API"
    );

    // Subscribe over WebSocket, trigger a run, and verify events + output + observation replay.
    let ws = WsClientHandle::spawn(runtime.handle(), endpoint.clone(), Some(token.clone()));
    ws.subscribe_runs();

    let mut inputs = serde_json::Map::new();
    inputs.insert("params.message".into(), json!("hello remote"));
    let started = runtime
        .block_on(client.start_run(&StartRunRequest { flow: None, inputs }))
        .unwrap();
    let run_id = started.run.run_id.clone();
    ws.subscribe_observation(
        ObservationTarget::Run {
            run_id: run_id.clone(),
        },
        true,
        None,
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_finished = false;
    let mut saw_obs_finished = false;
    let mut stderr_seen = String::new();
    let desc: WorkflowDescription = serde_json::from_value(info.description.clone()).unwrap();
    let parsed_run_id = RunId::try_from(run_id.clone()).unwrap();
    let reader = ObservationReader::detached(desc, parsed_run_id).unwrap();

    while Instant::now() < deadline && !(saw_finished && saw_obs_finished) {
        if let Some(ev) = ws.try_recv() {
            match ev {
                RemoteEvent::Message(msg) => match *msg {
                    WsServerMessage::RunEvent {
                        event: RunEvent::Finished { run },
                    } if run.run_id == run_id => {
                        assert_eq!(run.state, RunState::Succeeded);
                        assert_eq!(run.exit_code, Some(0));
                        saw_finished = true;
                    }
                    WsServerMessage::ObservationOutput { text, .. } => {
                        stderr_seen.push_str(&text);
                    }
                    WsServerMessage::ObservationFinished {
                        exit_code,
                        run_id: finished_id,
                        ..
                    } if finished_id == run_id => {
                        assert_eq!(exit_code, Some(0));
                        saw_obs_finished = true;
                    }
                    _ => {}
                },
                RemoteEvent::ObservationFrame(frame) => match frame.kind {
                    ObservationFrameKind::Logs => {
                        reader.ingest_logs_protobuf(&frame.payload).unwrap()
                    }
                    ObservationFrameKind::Traces => {
                        reader.ingest_traces_protobuf(&frame.payload).unwrap()
                    }
                },
                RemoteEvent::Connection(_) => {}
            }
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(saw_finished, "expected RunEvent::Finished");
    assert!(saw_obs_finished, "expected ObservationFinished");
    assert!(stderr_seen.contains("stderr-msg:hello remote"));

    let output = runtime.block_on(client.get_run_output(&run_id)).unwrap();
    let payload: serde_json::Value = serde_json::from_str(output.stdout.trim()).unwrap();
    assert_eq!(payload["echo"], "hello remote");
    assert_eq!(payload["has_key"], true);

    // Reload broadcasts GlobalEvent::WorkflowReloaded.
    let reloaded = runtime.block_on(client.reload()).unwrap();
    assert!(reloaded.server.is_some());
    let mut saw_reload = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !saw_reload {
        if let Some(RemoteEvent::Message(msg)) = ws.try_recv()
            && matches!(
                *msg,
                WsServerMessage::GlobalEvent {
                    event: GlobalEvent::WorkflowReloaded { .. }
                }
            )
        {
            saw_reload = true;
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(saw_reload, "expected GlobalEvent::WorkflowReloaded");

    drop(ws);
    server.shutdown();
}

#[test]
fn workflow_server_unix_socket_enforces_0600_and_supports_http_and_ws() {
    let root = tempfile::tempdir().unwrap();
    let runner = root.path().join("echo-runner");
    write_echo_runner(&runner);
    let sock = root.path().join("mf.sock");

    let config = WorkflowHubConfig::new(runner, RunOptions::default());
    let bind = BindConfig {
        tcp: None,
        unix: Some(sock.clone()),
    };
    let (server, _hub) = RunningServer::start_workflow(config, bind, AuthConfig::Disabled).unwrap();

    let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "unix socket must be owner-only 0600");

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let endpoint = RemoteEndpoint::parse(&server.endpoint_uri()).unwrap();
    let client = HttpClient::new(endpoint.clone(), None).unwrap();

    let info = runtime.block_on(client.server_info()).unwrap();
    assert_eq!(info.mode, ServerMode::Workflow);

    let ws = WsClientHandle::spawn(runtime.handle(), endpoint, None);
    ws.subscribe_runs();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_snapshot = false;
    while Instant::now() < deadline && !saw_snapshot {
        if let Some(RemoteEvent::Message(msg)) = ws.try_recv()
            && matches!(*msg, WsServerMessage::RunsSnapshot { .. })
        {
            saw_snapshot = true;
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(saw_snapshot, "expected RunsSnapshot over unix socket WS");

    drop(ws);
    server.shutdown();
    assert!(!sock.exists(), "unix socket should be removed on shutdown");
}

#[test]
fn non_loopback_bind_rejects_disabled_auth() {
    let root = tempfile::tempdir().unwrap();
    let runner = root.path().join("echo-runner");
    write_echo_runner(&runner);
    let config = WorkflowHubConfig::new(runner, RunOptions::default());
    let bind = BindConfig {
        tcp: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)),
        unix: None,
    };
    let err = RunningServer::start_workflow(config, bind, AuthConfig::Disabled).err();
    assert!(err.is_some(), "non-loopback without auth must be rejected");
}
