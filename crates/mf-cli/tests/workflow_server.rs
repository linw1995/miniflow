#![cfg(unix)]

#[path = "support/runner_fixture.rs"]
mod runner_fixture;

use mf_cli::server::{
    BindConfig, RunningServer, auth::AuthConfig, workflow_hub::WorkflowHubConfig,
};
use mf_protocol::{
    ErrorCode, GlobalEvent, ObservationFrameKind, ObservationTarget, ServerMode, WsServerMessage,
    workflow::{RestartPolicy, RunEvent, RunState, StartRunRequest},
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

fn write_autostart_runner(path: &Path, script: &str) {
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
    runner_fixture::write(path, Some(&manifest.to_bytes().unwrap()), script);
}

#[test]
fn workflow_server_autostart_restarts_on_failure_reloads_and_respects_manual_cancel() {
    let root = tempfile::tempdir().unwrap();
    let runner = root.path().join("resident-runner");
    let counter_file = root.path().join("attempts.txt");

    // Fails twice, then succeeds on attempt 3.
    write_autostart_runner(
        &runner,
        &format!(
            r#"
python3 - <<'PY'
import json, pathlib, sys
counter = pathlib.Path({counter:?})
count = int(counter.read_text().strip()) + 1 if counter.exists() else 1
counter.write_text(str(count))
print(json.dumps({{"attempt": count}}))
sys.exit(0 if count >= 3 else 1)
PY
"#,
            counter = counter_file.display().to_string()
        ),
    );

    let mut config = WorkflowHubConfig::new(runner.clone(), RunOptions::default());
    config.max_concurrent_runs = 1;
    config.autostart = true;
    config.restart_policy = RestartPolicy::OnFailure;
    config.restart_initial_backoff = Duration::from_millis(25);
    config.restart_max_backoff = Duration::from_millis(80);
    config.restart_backoff_reset_after = Duration::from_secs(60);

    let (server, _hub) = RunningServer::start_workflow(
        config,
        BindConfig::ephemeral_loopback(),
        AuthConfig::Disabled,
    )
    .unwrap();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let endpoint = RemoteEndpoint::parse(&server.endpoint_uri()).unwrap();
    let client = HttpClient::new(endpoint, None).unwrap();

    let info = runtime.block_on(client.server_info()).unwrap();
    let wf_info = info.workflow.expect("workflow info");
    assert!(wf_info.autostart);
    assert_eq!(wf_info.restart_policy, RestartPolicy::OnFailure);

    // Wait until the 3rd attempt succeeds automatically via exponential backoff restarts.
    let deadline = Instant::now() + Duration::from_secs(10);
    let runs = loop {
        let listed = runtime.block_on(client.list_runs()).unwrap().runs;
        if listed.len() >= 3 && listed.iter().any(|r| r.state == RunState::Succeeded) {
            break listed;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for autostart retries; got: {listed:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(runs.len(), 3);
    let failed_count = runs.iter().filter(|r| r.state == RunState::Failed).count();
    let succeeded_count = runs
        .iter()
        .filter(|r| r.state == RunState::Succeeded)
        .count();
    assert_eq!(failed_count, 2);
    assert_eq!(succeeded_count, 1);

    // Under OnFailure, succeeding must not trigger a 4th run.
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(runtime.block_on(client.list_runs()).unwrap().runs.len(), 3);

    // Replace binary with a long-lived resident script and reload: starts immediately.
    write_autostart_runner(
        &runner,
        r#"
python3 - <<'PY'
import sys, time
print("resident-v2", file=sys.stderr, flush=True)
time.sleep(30)
PY
"#,
    );
    let reloaded = runtime.block_on(client.reload()).unwrap();
    assert!(reloaded.warning.is_none());

    let active_v2 = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let listed = runtime.block_on(client.list_runs()).unwrap().runs;
            if let Some(running) = listed.iter().find(|r| r.state == RunState::Running) {
                break running.run_id.clone();
            }
            assert!(
                Instant::now() < deadline,
                "expected running v2 after reload"
            );
            std::thread::sleep(Duration::from_millis(15));
        }
    };

    // Reloading again while v2 is active (with max_concurrent_runs = 1) cancels v2 and starts v3.
    write_autostart_runner(
        &runner,
        r#"
python3 - <<'PY'
import sys, time
print("resident-v3", file=sys.stderr, flush=True)
time.sleep(30)
PY
"#,
    );
    runtime.block_on(client.reload()).unwrap();
    let v2_after = runtime.block_on(client.get_run(&active_v2)).unwrap();
    assert_eq!(v2_after.state, RunState::Cancelled);
    assert_eq!(v2_after.capture_error, None);

    let active_v3 = {
        let listed = runtime.block_on(client.list_runs()).unwrap().runs;
        let running: Vec<_> = listed
            .iter()
            .filter(|r| r.state == RunState::Running)
            .collect();
        assert_eq!(running.len(), 1);
        assert_ne!(running[0].run_id, active_v2);
        running[0].run_id.clone()
    };

    // Manually cancelling v3 must NOT trigger an automatic restart.
    runtime.block_on(client.cancel_run(&active_v3)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = runtime.block_on(client.get_run(&active_v3)).unwrap().state;
        if state == RunState::Cancelled {
            break;
        }
        assert!(Instant::now() < deadline, "timed out cancelling v3");
        std::thread::sleep(Duration::from_millis(15));
    }
    let count_after_cancel = runtime.block_on(client.list_runs()).unwrap().runs.len();
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(
        runtime.block_on(client.list_runs()).unwrap().runs.len(),
        count_after_cancel,
        "manual cancel must not trigger autostart restart"
    );

    server.shutdown();
}
