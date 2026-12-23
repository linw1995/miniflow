#![cfg(unix)]

#[path = "support/examples.rs"]
#[allow(dead_code)]
mod example_support;
#[path = "support/runner_fixture.rs"]
mod runner_fixture;
#[path = "support/terminal.rs"]
mod terminal;

use mf_cli::server::{
    BindConfig, RunningServer,
    auth::AuthConfig,
    multi_flow_hub::{InitialFlowSpec, MultiFlowHub, MultiFlowHubConfig},
};
use mf_compiler::{CompileRequest, SupportPackages, compile_project};
use mf_protocol::{
    ErrorCode, ErrorReply, GlobalEvent, ObservationFrameKind, ObservationTarget, ServerInfo,
    ServerMode, WsServerMessage,
    flows::{CompileFlowRequest, FlowInfo, FlowKind, FlowsListReply, RegisterFlowRequest},
    workflow::{
        RestartPolicy, RunEvent, RunLogsReply, RunOutputReply, RunSpansReply, RunState, RunSummary,
        RunsListReply, StartRunReply,
    },
};
use mf_runtime::{
    CompiledGraph, ExecutionContext, Inputs, NodeExecutionError, NodeMetadata, NodePorts,
    NodeRegistry, NodeResult, Outputs, PortSpec, TaskFlowNode, TaskNode, ValueRef, ValueType,
    WorkflowManifest, execute_node_in_context,
};
use mf_tui::remote::{RemoteEndpoint, RemoteEvent, WsClientHandle};
use mfn_llm::test_support::{Reply, Server as Provider};
use mfn_server as _;
use reqwest::StatusCode;
use serde_json::json;
use std::{
    collections::BTreeMap,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

fn write_workflow_runner(path: &Path, tag: &str) {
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
                    "sleep_ms": { "type": ValueType::Int64, "required": false }
                }
            },
            "stdin": {}
        }))
        .unwrap(),
    )
    .unwrap();
    let script = format!(
        r#"
python3 - "$@" <<'PY'
import json, sys, time
args = sys.argv[1:]
data = {{}}
for i, a in enumerate(args):
    if a == "--inputs-file" and i + 1 < len(args):
        with open(args[i + 1], "r", encoding="utf-8") as f:
            data = json.load(f)
sleep_ms = data.get("params.sleep_ms", 0)
if sleep_ms and sleep_ms > 0:
    time.sleep(sleep_ms / 1000.0)
msg = data.get("params.message", "")
print(json.dumps({{"tag": {tag:?}, "echo": msg}}))
print(f"stderr:{tag}:{{msg}}", file=sys.stderr)
PY
"#
    );
    runner_fixture::write(path, Some(&manifest.to_bytes().unwrap()), &script);
}

fn write_chat_runner(path: &Path, reply_prefix: &str) {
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
    let script = format!(
        r#"
python3 - "$@" <<'PY'
import json, sys
args = sys.argv[1:]
data = {{}}
for i, a in enumerate(args):
    if a == "--inputs-file" and i + 1 < len(args):
        with open(args[i + 1], "r", encoding="utf-8") as f:
            data = json.load(f)
messages = data.get("start.messages", [])
last_user = ""
for m in reversed(messages):
    if isinstance(m, dict) and m.get("role") == "user":
        content = m.get("content", "")
        last_user = content if isinstance(content, str) else str(content)
        break
print(json.dumps({{
    "append": {{
        "status": "succeeded",
        "messages": [{{"role": "assistant", "content": f"{reply_prefix}:{{last_user}}"}}],
        "usages": []
    }}
}}))
PY
"#
    );
    runner_fixture::write(path, Some(&manifest.to_bytes().unwrap()), &script);
}

fn compile_chat_title(root: &Path) -> PathBuf {
    let runner = root.join("chat-title");
    let sources = root.join("sources");
    std::fs::create_dir_all(&sources).unwrap();
    let definition = example_support::stage_example(&sources, "chat-title-flow.json");
    compile_project(&CompileRequest {
        definition: &definition,
        output: &runner,
        build_dir: Some(&sources.join("build")),
        locked: false,
        support: &local_support_packages(),
    })
    .unwrap();
    runner
}

fn local_support_packages() -> SupportPackages {
    SupportPackages::Local {
        crates_dir: Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf(),
    }
}

struct SecretTokenNode(String);

impl TaskNode for SecretTokenNode {
    fn execute(
        &self,
        _inputs: Inputs,
        _context: &mut ExecutionContext,
    ) -> Result<NodeResult, NodeExecutionError> {
        Ok(NodeResult::from(Outputs::from([(
            "token".into(),
            ValueRef::from(self.0.clone()).into_secret(),
        )])))
    }
}

fn seed_secret_token(ctx: &mut ExecutionContext, token: String) {
    let node = TaskFlowNode {
        definition_id: "params".into(),
        node: Box::new(SecretTokenNode(token)),
        metadata: NodeMetadata {
            ports: NodePorts {
                inputs: vec![],
                outputs: vec![PortSpec::new("token", ValueType::String, true)],
            },
            ..Default::default()
        },
        output_keys: Default::default(),
    };
    execute_node_in_context(&node, &[], ctx).unwrap();
}

fn try_run_node(
    registry: &NodeRegistry,
    kind: &str,
    config: serde_json::Value,
    inputs: Inputs,
    context: &mut ExecutionContext,
) -> Result<BTreeMap<String, ValueRef>, NodeExecutionError> {
    let prepared = registry
        .get(kind)
        .unwrap_or_else(|| panic!("missing builtin node `{kind}`"))
        .instantiate(config)
        .unwrap_or_else(|e| panic!("failed to instantiate `{kind}`: {e}"));
    prepared
        .execution
        .as_task_node()
        .expect("task node")
        .execute(inputs, context)
        .map(|res| res.outputs)
}

fn run_node(
    registry: &NodeRegistry,
    kind: &str,
    config: serde_json::Value,
    inputs: Inputs,
    context: &mut ExecutionContext,
) -> BTreeMap<String, ValueRef> {
    try_run_node(registry, kind, config, inputs, context)
        .unwrap_or_else(|e| panic!("node `{kind}` failed: {e}"))
}

#[test]
fn multi_flow_server_hosts_mixed_flows_events_and_builtin_management_nodes() {
    let root = tempfile::tempdir().unwrap();
    let wf_a = root.path().join("echo-a");
    let wf_b = root.path().join("echo-b");
    let chat_exe = compile_chat_title(root.path());
    write_workflow_runner(&wf_a, "A");
    write_workflow_runner(&wf_b, "B");
    let provider = Provider::start(vec![
        Reply::stream_text("assistant:ping from node"),
        Reply::text("Orchestrated chat"),
    ]);

    let auth = AuthConfig::generate();
    let token = auth.token().unwrap().to_owned();
    let (server, _hub) = RunningServer::start_multi_flow(
        MultiFlowHubConfig::default(),
        BindConfig::ephemeral_loopback(),
        auth,
    )
    .unwrap();
    let base = server.endpoint_uri();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let endpoint = RemoteEndpoint::parse(&base).unwrap();
    let ws = WsClientHandle::spawn(runtime.handle(), endpoint, Some(token.clone()));
    ws.subscribe_runs();

    // Register two workflow flows and one chat flow dynamically.
    for (name, kind, exe, arguments) in [
        ("alpha", FlowKind::Workflow, &wf_a, vec![]),
        ("beta", FlowKind::Workflow, &wf_b, vec![]),
        (
            "assistant",
            FlowKind::Chat,
            &chat_exe,
            vec![
                "--params.base_url".into(),
                provider.base_url.clone(),
                "--params.model".into(),
                "fixture-model".into(),
                "--params.api_key".into(),
                "synthetic-key".into(),
            ],
        ),
    ] {
        let req = RegisterFlowRequest {
            name: name.into(),
            kind,
            executable: exe.display().to_string(),
            arguments,
            inputs: None,
            inputs_file: None,
            verbose: 0,
            chat_db: None,
            chat_profile: None,
            max_concurrent_runs: None,
            max_active_sessions: None,
            autostart: false,
            restart_policy: None,
            replace: false,
        };
        let resp = runtime
            .block_on(
                http.post(format!("{base}/api/v1/flows"))
                    .bearer_auth(&token)
                    .json(&req)
                    .send(),
            )
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let info: FlowInfo = runtime.block_on(resp.json()).unwrap();
        assert_eq!(info.name, name);
        assert_eq!(info.kind, kind);
    }

    // Duplicate registration without replace=true fails with 409 Conflict.
    let dup = runtime
        .block_on(
            http.post(format!("{base}/api/v1/flows"))
                .bearer_auth(&token)
                .json(&json!({
                    "name": "alpha",
                    "kind": "workflow",
                    "executable": wf_a.display().to_string()
                }))
                .send(),
        )
        .unwrap();
    assert_eq!(dup.status(), StatusCode::CONFLICT);
    let err: ErrorReply = runtime.block_on(dup.json()).unwrap();
    assert_eq!(err.code, ErrorCode::Conflict);

    // ServerInfo reports MultiFlow mode with all three flows.
    let info: ServerInfo = runtime
        .block_on(
            http.get(format!("{base}/api/v1/server"))
                .bearer_auth(&token)
                .send(),
        )
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<ServerInfo>()
        .into_future_block(&runtime);
    assert_eq!(info.mode, ServerMode::MultiFlow);
    assert_eq!(info.flows.as_ref().unwrap().len(), 3);

    // Kind mismatch returns 400 BadRequest.
    let mismatch = runtime
        .block_on(
            http.post(format!("{base}/api/v1/flows/assistant/runs"))
                .bearer_auth(&token)
                .json(&json!({}))
                .send(),
        )
        .unwrap();
    assert_eq!(mismatch.status(), StatusCode::BAD_REQUEST);

    // Exercise mfn-server builtin nodes (run_start, run_get [with wait/include_output], run_list, run_cancel)
    // using ConfigTemplate for secret token injection!
    let registry = NodeRegistry::from_inventory().unwrap();
    let mut ctx = ExecutionContext::default();
    seed_secret_token(&mut ctx, token.clone());
    let node_cfg = json!({
        "endpoint": base,
        "token": {"$ref": "params.token"}
    });

    let start_a = run_node(
        &registry,
        mfn_server::RUN_START_KIND,
        node_cfg.clone(),
        Inputs::from([
            ("flow".into(), ValueRef::from("alpha")),
            (
                "inputs".into(),
                ValueRef::from(json!({"params.message": "hello-alpha"})),
            ),
        ]),
        &mut ctx,
    );
    let run_a_id = start_a["run_id"].as_str().unwrap().to_owned();
    assert_eq!(start_a["flow"].as_str(), Some("alpha"));

    let start_b = run_node(
        &registry,
        mfn_server::RUN_START_KIND,
        node_cfg.clone(),
        Inputs::from([
            ("flow".into(), ValueRef::from("beta")),
            (
                "inputs".into(),
                ValueRef::from(json!({"params.message": "hello-beta"})),
            ),
        ]),
        &mut ctx,
    );
    let run_b_id = start_b["run_id"].as_str().unwrap().to_owned();
    assert_eq!(start_b["flow"].as_str(), Some("beta"));

    // Wait for both runs via builtin.server.run_get (wait=true, include_output=true).
    let wait_a = run_node(
        &registry,
        mfn_server::RUN_GET_KIND,
        node_cfg.clone(),
        Inputs::from([
            ("flow".into(), ValueRef::from("alpha")),
            ("run_id".into(), ValueRef::from(run_a_id.clone())),
            ("wait".into(), ValueRef::from(true)),
            ("include_output".into(), ValueRef::from(true)),
            ("poll_interval_ms".into(), ValueRef::from(20_u64)),
        ]),
        &mut ctx,
    );
    assert_eq!(wait_a["state"].as_str(), Some("succeeded"));
    assert_eq!(wait_a["succeeded"].as_bool(), Some(true));
    let out_a: serde_json::Value =
        serde_json::from_str(wait_a["stdout"].as_str().unwrap().trim()).unwrap();
    assert_eq!(out_a, json!({"tag": "A", "echo": "hello-alpha"}));

    let wait_b = run_node(
        &registry,
        mfn_server::RUN_GET_KIND,
        node_cfg.clone(),
        Inputs::from([
            ("flow".into(), ValueRef::from("beta")),
            ("run_id".into(), ValueRef::from(run_b_id.clone())),
            ("wait".into(), ValueRef::from(true)),
            ("include_output".into(), ValueRef::from(true)),
            ("poll_interval_ms".into(), ValueRef::from(20_u64)),
        ]),
        &mut ctx,
    );
    assert_eq!(wait_b["state"].as_str(), Some("succeeded"));
    let out_b: serde_json::Value =
        serde_json::from_str(wait_b["stdout"].as_str().unwrap().trim()).unwrap();
    assert_eq!(out_b, json!({"tag": "B", "echo": "hello-beta"}));

    // Non-blocking run_get (with and without include_output) and run_list.
    let got_a = run_node(
        &registry,
        mfn_server::RUN_GET_KIND,
        node_cfg.clone(),
        Inputs::from([("run_id".into(), ValueRef::from(run_a_id.clone()))]),
        &mut ctx,
    );
    assert_eq!(got_a["finished"].as_bool(), Some(true));
    assert_eq!(got_a["exit_code"].as_i64(), Some(0));
    assert!(got_a["stdout"].is_null());

    let fetched_out = run_node(
        &registry,
        mfn_server::RUN_GET_KIND,
        node_cfg.clone(),
        Inputs::from([
            ("flow".into(), ValueRef::from("beta")),
            ("run_id".into(), ValueRef::from(run_b_id.clone())),
            ("include_output".into(), ValueRef::from(true)),
        ]),
        &mut ctx,
    );
    assert!(
        fetched_out["stderr"]
            .as_str()
            .unwrap()
            .contains("stderr:B:hello-beta")
    );

    let all_runs = run_node(
        &registry,
        mfn_server::RUN_LIST_KIND,
        node_cfg.clone(),
        Inputs::new(),
        &mut ctx,
    );
    assert_eq!(all_runs["runs"].as_array().unwrap().len(), 2);

    // Start a slower run, verify wait=false is an immediate fast query (rejecting poll_interval_ms),
    // verify dynamic per-call timeout_ms bounds wait=true, then cancel via builtin.server.run_cancel.
    let slow = run_node(
        &registry,
        mfn_server::RUN_START_KIND,
        node_cfg.clone(),
        Inputs::from([
            ("flow".into(), ValueRef::from("alpha")),
            (
                "inputs".into(),
                ValueRef::from(json!({"params.message": "slow", "params.sleep_ms": 5000})),
            ),
        ]),
        &mut ctx,
    );
    let slow_id = slow["run_id"].as_str().unwrap().to_owned();
    let fast_check = run_node(
        &registry,
        mfn_server::RUN_GET_KIND,
        node_cfg.clone(),
        Inputs::from([
            ("flow".into(), ValueRef::from("alpha")),
            ("run_id".into(), ValueRef::from(slow_id.clone())),
            ("wait".into(), ValueRef::from(false)),
        ]),
        &mut ctx,
    );
    assert_eq!(fast_check["state"].as_str(), Some("running"));
    assert_eq!(fast_check["finished"].as_bool(), Some(false));

    // Passing poll_interval_ms with wait=false is rejected.
    let invalid_poll = try_run_node(
        &registry,
        mfn_server::RUN_GET_KIND,
        node_cfg.clone(),
        Inputs::from([
            ("flow".into(), ValueRef::from("alpha")),
            ("run_id".into(), ValueRef::from(slow_id.clone())),
            ("wait".into(), ValueRef::from(false)),
            ("poll_interval_ms".into(), ValueRef::from(50_u64)),
        ]),
        &mut ctx,
    );
    assert!(invalid_poll.is_err());

    // Dynamic input timeout_ms bounds wait=true and fails cleanly when exceeded.
    let timed_out = try_run_node(
        &registry,
        mfn_server::RUN_GET_KIND,
        node_cfg.clone(),
        Inputs::from([
            ("flow".into(), ValueRef::from("alpha")),
            ("run_id".into(), ValueRef::from(slow_id.clone())),
            ("wait".into(), ValueRef::from(true)),
            ("poll_interval_ms".into(), ValueRef::from(20_u64)),
            ("timeout_ms".into(), ValueRef::from(120_u64)),
        ]),
        &mut ctx,
    );
    let timeout_err = timed_out.expect_err("expected dynamic timeout_ms to expire");
    assert!(
        timeout_err.to_string().contains("timed out after 120 ms"),
        "unexpected error: {timeout_err}"
    );

    let _cancelled = run_node(
        &registry,
        mfn_server::RUN_CANCEL_KIND,
        node_cfg.clone(),
        Inputs::from([
            ("flow".into(), ValueRef::from("alpha")),
            ("run_id".into(), ValueRef::from(slow_id.clone())),
        ]),
        &mut ctx,
    );
    let slow_wait = run_node(
        &registry,
        mfn_server::RUN_GET_KIND,
        node_cfg.clone(),
        Inputs::from([
            ("flow".into(), ValueRef::from("alpha")),
            ("run_id".into(), ValueRef::from(slow_id)),
            ("wait".into(), ValueRef::from(true)),
            ("poll_interval_ms".into(), ValueRef::from(20_u64)),
        ]),
        &mut ctx,
    );
    assert_eq!(slow_wait["state"].as_str(), Some("cancelled"));

    // Exercise mfn-server chat session management nodes against the registered chat flow!
    let created = run_node(
        &registry,
        mfn_server::CHAT_CREATE_SESSION_KIND,
        node_cfg.clone(),
        Inputs::from([
            ("flow".into(), ValueRef::from("assistant")),
            ("title".into(), ValueRef::from("Orchestrated chat")),
        ]),
        &mut ctx,
    );
    let session_id = created["session_id"].as_str().unwrap().to_owned();

    let sessions = run_node(
        &registry,
        mfn_server::CHAT_LIST_SESSIONS_KIND,
        node_cfg.clone(),
        Inputs::from([("flow".into(), ValueRef::from("assistant"))]),
        &mut ctx,
    );
    assert_eq!(sessions["sessions"].as_array().unwrap().len(), 1);

    let submitted = run_node(
        &registry,
        mfn_server::CHAT_SUBMIT_TURN_KIND,
        node_cfg.clone(),
        Inputs::from([
            ("flow".into(), ValueRef::from("assistant")),
            ("session_id".into(), ValueRef::from(session_id.clone())),
            ("prompt".into(), ValueRef::from("ping from node")),
        ]),
        &mut ctx,
    );
    assert_eq!(submitted["kind"].as_str(), Some("started"));

    let waited_chat = run_node(
        &registry,
        mfn_server::CHAT_GET_STATE_KIND,
        node_cfg.clone(),
        Inputs::from([
            ("flow".into(), ValueRef::from("assistant")),
            ("session_id".into(), ValueRef::from(session_id.clone())),
            ("wait".into(), ValueRef::from(true)),
            ("poll_interval_ms".into(), ValueRef::from(20_u64)),
        ]),
        &mut ctx,
    );
    assert_eq!(
        waited_chat["succeeded"].as_bool(),
        Some(true),
        "chat wait failed: {waited_chat:?}"
    );

    let state = run_node(
        &registry,
        mfn_server::CHAT_GET_STATE_KIND,
        node_cfg.clone(),
        Inputs::from([
            ("flow".into(), ValueRef::from("assistant")),
            ("session_id".into(), ValueRef::from(session_id.clone())),
        ]),
        &mut ctx,
    );
    assert_eq!(state["running"].as_bool(), Some(false));

    let messages = run_node(
        &registry,
        mfn_server::CHAT_MESSAGES_KIND,
        node_cfg.clone(),
        Inputs::from([
            ("flow".into(), ValueRef::from("assistant")),
            ("session_id".into(), ValueRef::from(session_id.clone())),
        ]),
        &mut ctx,
    );
    let msgs = messages["messages"].as_array().unwrap();
    assert!(
        msgs.iter()
            .any(|m| { m.to_string().contains("assistant:ping from node") }),
        "expected assistant reply in messages: {msgs:?}"
    );

    // Cancel on idle chat session returns cleanly.
    let cancel_chat = run_node(
        &registry,
        mfn_server::CHAT_CANCEL_SESSION_KIND,
        node_cfg,
        Inputs::from([
            ("flow".into(), ValueRef::from("assistant")),
            ("session_id".into(), ValueRef::from(session_id)),
        ]),
        &mut ctx,
    );
    assert!(cancel_chat["session_id"].as_str().is_some());

    // Reload and unregister a flow, then verify WebSocket observed flow & run events.
    let reload_resp = runtime
        .block_on(
            http.post(format!("{base}/api/v1/flows/beta/reload"))
                .bearer_auth(&token)
                .send(),
        )
        .unwrap();
    assert_eq!(reload_resp.status(), StatusCode::OK);

    let del_resp = runtime
        .block_on(
            http.delete(format!("{base}/api/v1/flows/beta"))
                .bearer_auth(&token)
                .send(),
        )
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);

    let mut saw_registered = false;
    let mut saw_reloaded = false;
    let mut saw_unregistered = false;
    let mut saw_finished_a = false;
    let mut saw_finished_b = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline
        && !(saw_registered && saw_reloaded && saw_unregistered && saw_finished_a && saw_finished_b)
    {
        if let Some(RemoteEvent::Message(msg)) = ws.try_recv() {
            match *msg {
                WsServerMessage::GlobalEvent {
                    event: GlobalEvent::FlowRegistered { .. },
                } => saw_registered = true,
                WsServerMessage::GlobalEvent {
                    event: GlobalEvent::FlowReloaded { flow, .. },
                } if flow.name == "beta" => saw_reloaded = true,
                WsServerMessage::GlobalEvent {
                    event: GlobalEvent::FlowUnregistered { name },
                } if name == "beta" => saw_unregistered = true,
                WsServerMessage::RunEvent {
                    event: RunEvent::Finished { run },
                } => {
                    if run.run_id == run_a_id && run.flow.as_deref() == Some("alpha") {
                        saw_finished_a = true;
                    }
                    if run.run_id == run_b_id && run.flow.as_deref() == Some("beta") {
                        saw_finished_b = true;
                    }
                }
                _ => {}
            }
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(saw_registered, "expected FlowRegistered event");
    assert!(saw_reloaded, "expected FlowReloaded event");
    assert!(saw_unregistered, "expected FlowUnregistered event");
    assert!(saw_finished_a, "expected RunEvent::Finished for alpha");
    assert!(saw_finished_b, "expected RunEvent::Finished for beta");

    drop(ws);
    server.shutdown();
}

#[test]
fn multi_flow_server_persists_flows_locks_state_dir_and_works_over_unix_socket() {
    let root = tempfile::tempdir().unwrap();
    let state_dir = root.path().join("state");
    let sock = root.path().join("server.sock");
    let wf_exe = root.path().join("echo-runner");
    let chat_exe = root.path().join("chat-runner");
    write_workflow_runner(&wf_exe, "PERSIST");
    write_chat_runner(&chat_exe, "persisted-chat");

    let cfg = MultiFlowHubConfig {
        state_dir: Some(state_dir.clone()),
        ..Default::default()
    };
    let (server, hub) = RunningServer::start_multi_flow(
        cfg.clone(),
        BindConfig {
            tcp: None,
            unix: Some(sock.clone()),
        },
        AuthConfig::Disabled,
    )
    .unwrap();

    // Second server cannot lock the same state_dir while the first is active.
    assert!(MultiFlowHub::open(cfg.clone()).is_err());

    // Register workflow + chat flows.
    hub.register_flow(RegisterFlowRequest {
        name: "echo".into(),
        kind: FlowKind::Workflow,
        executable: wf_exe.display().to_string(),
        arguments: vec![],
        inputs: None,
        inputs_file: None,
        verbose: 0,
        chat_db: None,
        chat_profile: None,
        max_concurrent_runs: None,
        max_active_sessions: None,
        autostart: false,
        restart_policy: None,
        replace: false,
    })
    .unwrap();
    hub.register_flow(RegisterFlowRequest {
        name: "chat".into(),
        kind: FlowKind::Chat,
        executable: chat_exe.display().to_string(),
        arguments: vec![],
        inputs: None,
        inputs_file: None,
        verbose: 0,
        chat_db: None,
        chat_profile: None,
        max_concurrent_runs: None,
        max_active_sessions: None,
        autostart: false,
        restart_policy: None,
        replace: false,
    })
    .unwrap();

    // Persisted flows.json has 0600 permissions.
    let flows_file = state_dir.join("flows.json");
    let mode = std::fs::metadata(&flows_file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // Exercise mfn-server over Unix domain socket (`unix://...`).
    let registry = NodeRegistry::from_inventory().unwrap();
    let mut ctx = ExecutionContext::default();
    let unix_cfg = json!({
        "endpoint": format!("unix://{}", sock.display()),
        "flow": "chat"
    });
    let created = run_node(
        &registry,
        mfn_server::CHAT_CREATE_SESSION_KIND,
        unix_cfg.clone(),
        Inputs::from([("title".into(), ValueRef::from("Survived restart"))]),
        &mut ctx,
    );
    let session_id = created["session_id"].as_str().unwrap().to_owned();

    // Stop the first server and restart with the same state_dir.
    server.shutdown();
    drop(hub);

    let (restarted, restarted_hub) = RunningServer::start_multi_flow(
        cfg,
        BindConfig {
            tcp: None,
            unix: Some(sock.clone()),
        },
        AuthConfig::Disabled,
    )
    .unwrap();

    let flows = restarted_hub.list_flows();
    assert_eq!(flows.len(), 2);
    assert!(
        flows
            .iter()
            .any(|f| f.name == "echo" && f.kind == FlowKind::Workflow)
    );
    assert!(
        flows
            .iter()
            .any(|f| f.name == "chat" && f.kind == FlowKind::Chat)
    );

    // Previously created chat session is still present after restart, and workflow still executes.
    let listed = run_node(
        &registry,
        mfn_server::CHAT_LIST_SESSIONS_KIND,
        unix_cfg,
        Inputs::new(),
        &mut ctx,
    );
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(
        listed["sessions"].as_array().unwrap()[0]["id"].as_str(),
        Some(session_id.as_str())
    );

    let run_cfg = json!({
        "endpoint": format!("unix://{}", sock.display()),
        "flow": "echo"
    });
    let started = run_node(
        &registry,
        mfn_server::RUN_START_KIND,
        run_cfg.clone(),
        Inputs::from([(
            "inputs".into(),
            ValueRef::from(json!({"params.message": "after-restart"})),
        )]),
        &mut ctx,
    );
    let waited = run_node(
        &registry,
        mfn_server::RUN_GET_KIND,
        run_cfg,
        Inputs::from([
            ("run_id".into(), started["run_id"].clone()),
            ("wait".into(), ValueRef::from(true)),
            ("include_output".into(), ValueRef::from(true)),
            ("poll_interval_ms".into(), ValueRef::from(20_u64)),
        ]),
        &mut ctx,
    );
    assert_eq!(waited["state"].as_str(), Some("succeeded"));
    let parsed: serde_json::Value =
        serde_json::from_str(waited["stdout"].as_str().unwrap().trim()).unwrap();
    assert_eq!(parsed, json!({"tag": "PERSIST", "echo": "after-restart"}));

    restarted.shutdown();
}

#[test]
fn multi_flow_server_compiles_inline_definition_and_executes_runs() {
    let root = tempfile::tempdir().unwrap();
    let state_dir = root.path().join("state");
    let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf();
    let core_path = crates_dir.join("builtin-nodes/core");

    let cfg = MultiFlowHubConfig {
        state_dir: Some(state_dir.clone()),
        support_packages: local_support_packages(),
        ..Default::default()
    };
    let (server, hub) = RunningServer::start_multi_flow(
        cfg,
        BindConfig::ephemeral_loopback(),
        AuthConfig::Disabled,
    )
    .unwrap();
    let base = server.endpoint_uri();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    let inline_definition = json!({
        "version": "2026-10-03",
        "dependencies": {
            "core": {
                "package": "mfn-core",
                "path": core_path
            }
        },
        "nodes": [
            {
                "id": "params",
                "kind": "builtin.parameters",
                "config": {
                    "parameters": {
                        "greeting": { "type": "string" }
                    }
                }
            }
        ],
        "outputs": [
            { "name": "greeting", "node": "params", "port": "greeting" }
        ]
    });

    let compile_req = CompileFlowRequest {
        name: "greeter".into(),
        kind: FlowKind::Workflow,
        definition_path: None,
        definition: Some(inline_definition),
        output: None,
        build_dir: None,
        locked: false,
        telemetry: true,
        mode: None,
        bundle_actors: false,
        arguments: vec![],
        inputs: None,
        inputs_file: None,
        verbose: 0,
        chat_db: None,
        chat_profile: None,
        max_concurrent_runs: None,
        max_active_sessions: None,
        autostart: false,
        restart_policy: None,
        replace: false,
    };

    let compiled: FlowInfo = runtime.block_on(async {
        let resp = http
            .post(format!("{base}/api/v1/flows/compile"))
            .json(&compile_req)
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let body = resp.text().await.unwrap();
        assert_eq!(status, StatusCode::CREATED, "compile failed: {body}");
        serde_json::from_str(&body).unwrap()
    });
    assert_eq!(compiled.name, "greeter");
    assert_eq!(compiled.kind, FlowKind::Workflow);
    assert!(compiled.definition.is_some());
    assert!(PathBuf::from(&compiled.executable).exists());

    // Start a run of the freshly compiled flow and wait for its output.
    let started: StartRunReply = runtime.block_on(async {
        http.post(format!("{base}/api/v1/flows/greeter/runs"))
            .json(&json!({ "inputs": { "params.greeting": "compiled-on-server" } }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    });
    assert_eq!(started.run.flow.as_deref(), Some("greeter"));

    let deadline = Instant::now() + Duration::from_secs(10);
    let final_run: RunSummary = loop {
        let run: RunSummary = runtime.block_on(async {
            http.get(format!(
                "{base}/api/v1/flows/greeter/runs/{}",
                started.run.run_id
            ))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
        });
        if run.state.is_terminal() {
            break run;
        }
        assert!(Instant::now() < deadline, "compiled flow run timed out");
        std::thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(final_run.state, RunState::Succeeded);

    let output: RunOutputReply = runtime.block_on(async {
        http.get(format!(
            "{base}/api/v1/flows/greeter/runs/{}/output",
            started.run.run_id
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
    });
    let payload: serde_json::Value = serde_json::from_str(output.stdout.trim()).unwrap();
    assert_eq!(payload, json!({"greeting": "compiled-on-server"}));

    // Verify GET /api/v1/flows and GET /api/v1/runs list the compiled flow and its run.
    let flows: FlowsListReply = runtime.block_on(async {
        http.get(format!("{base}/api/v1/flows"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    });
    assert_eq!(flows.flows.len(), 1);
    let runs: RunsListReply = runtime.block_on(async {
        http.get(format!("{base}/api/v1/runs"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    });
    assert_eq!(runs.runs.len(), 1);

    // Recompile and reload the server-compiled flow using its cached build directory.
    let recompiled = runtime.block_on(async {
        http.post(format!("{base}/api/v1/flows/greeter/reload?recompile=true"))
            .send()
            .await
            .unwrap()
    });
    assert_eq!(recompiled.status(), StatusCode::OK);

    // Verify observations.sqlite was created with 0600 permissions before restart.
    let obs_db = state_dir.join("observations.sqlite");
    let obs_mode = std::fs::metadata(&obs_db).unwrap().permissions().mode() & 0o777;
    assert_eq!(obs_mode, 0o600);

    // Shut down and restart the server against the same state_dir.
    server.shutdown();
    drop(hub);

    let (restarted, _restarted_hub) = RunningServer::start_multi_flow(
        MultiFlowHubConfig {
            state_dir: Some(state_dir),
            support_packages: local_support_packages(),
            ..Default::default()
        },
        BindConfig::ephemeral_loopback(),
        AuthConfig::Disabled,
    )
    .unwrap();
    let restarted_base = restarted.endpoint_uri();
    let run_id = started.run.run_id.clone();

    // Layer 1: Historical run metadata and output survive server restart.
    let persisted_runs: RunsListReply = runtime.block_on(async {
        http.get(format!("{restarted_base}/api/v1/runs"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    });
    assert!(persisted_runs.runs.iter().any(|r| r.run_id == run_id));

    let persisted_run: RunSummary = runtime.block_on(async {
        http.get(format!("{restarted_base}/api/v1/runs/{run_id}"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    });
    assert_eq!(persisted_run.state, RunState::Succeeded);

    let persisted_output: RunOutputReply = runtime.block_on(async {
        http.get(format!("{restarted_base}/api/v1/runs/{run_id}/output"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    });
    let persisted_payload: serde_json::Value =
        serde_json::from_str(persisted_output.stdout.trim()).unwrap();
    assert_eq!(persisted_payload, json!({"greeting": "compiled-on-server"}));

    // Layer 2: Structured SQL-indexed spans and logs are queryable after restart.
    let spans_reply: RunSpansReply = runtime.block_on(async {
        http.get(format!("{restarted_base}/api/v1/runs/{run_id}/spans"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    });
    assert_eq!(spans_reply.run_id, run_id);
    assert!(
        !spans_reply.spans.is_empty(),
        "expected persisted OTLP spans from telemetry-enabled runner"
    );
    let wf_spans: RunSpansReply = runtime.block_on(async {
        http.get(format!(
            "{restarted_base}/api/v1/flows/greeter/runs/{run_id}/spans?name=mf.workflow&limit=10"
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
    });
    assert_eq!(wf_spans.spans.len(), 1);
    assert_eq!(wf_spans.spans[0].name, "mf.workflow");

    let logs_reply: RunLogsReply = runtime.block_on(async {
        http.get(format!(
            "{restarted_base}/api/v1/flows/greeter/runs/{run_id}/logs?limit=100"
        ))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
    });
    assert_eq!(logs_reply.run_id, run_id);
    assert!(
        !logs_reply.logs.is_empty(),
        "expected persisted OTLP lifecycle logs from telemetry-enabled runner"
    );
    let top_logs: RunLogsReply = runtime.block_on(async {
        http.get(format!("{restarted_base}/api/v1/runs/{run_id}/logs"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    });
    assert_eq!(top_logs.logs.len(), logs_reply.logs.len());

    // Invalid filter queries fail cleanly with 400 Bad Request.
    for bad_query in [
        format!("{restarted_base}/api/v1/runs/{run_id}/spans?status=bogus"),
        format!("{restarted_base}/api/v1/runs/{run_id}/spans?status=ok&status_code=2"),
        format!("{restarted_base}/api/v1/runs/{run_id}/spans?min_duration_ns=-5"),
        format!("{restarted_base}/api/v1/runs/{run_id}/logs?severity=bogus"),
        format!("{restarted_base}/api/v1/runs/{run_id}/logs?severity=info&severity_min=17"),
        format!("{restarted_base}/api/v1/runs/{run_id}/logs?severity_min=99"),
    ] {
        let status =
            runtime.block_on(async { http.get(&bad_query).send().await.unwrap().status() });
        assert_eq!(status, StatusCode::BAD_REQUEST, "url: {bad_query}");
    }

    // Exercise mfn-server builtin.server.run_spans and builtin.server.run_logs with filters & pagination.
    let registry = NodeRegistry::from_inventory().unwrap();
    let mut ctx = ExecutionContext::default();
    let obs_cfg = json!({ "endpoint": restarted_base });

    let node_spans = run_node(
        &registry,
        mfn_server::RUN_SPANS_KIND,
        obs_cfg.clone(),
        Inputs::from([
            ("flow".into(), ValueRef::from("greeter")),
            ("run_id".into(), ValueRef::from(run_id.clone())),
            ("name".into(), ValueRef::from("mf.node")),
            ("node_id".into(), ValueRef::from("params")),
        ]),
        &mut ctx,
    );
    assert_eq!(node_spans["count"].as_u64(), Some(1));
    assert_eq!(node_spans["has_more"].as_bool(), Some(false));
    assert!(node_spans["next_offset"].is_null());
    let param_span_id = node_spans["spans"].as_array().unwrap()[0]["span_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let span_page1 = run_node(
        &registry,
        mfn_server::RUN_SPANS_KIND,
        obs_cfg.clone(),
        Inputs::from([
            ("run_id".into(), ValueRef::from(run_id.clone())),
            ("limit".into(), ValueRef::from(1_u64)),
        ]),
        &mut ctx,
    );
    assert_eq!(span_page1["count"].as_u64(), Some(1));
    assert_eq!(span_page1["has_more"].as_bool(), Some(true));
    assert_eq!(span_page1["next_offset"].as_u64(), Some(1));

    let span_page2 = run_node(
        &registry,
        mfn_server::RUN_SPANS_KIND,
        obs_cfg.clone(),
        Inputs::from([
            ("run_id".into(), ValueRef::from(run_id.clone())),
            ("offset".into(), span_page1["next_offset"].clone()),
            ("limit".into(), ValueRef::from(10_u64)),
        ]),
        &mut ctx,
    );
    assert!(span_page2["count"].as_u64().unwrap() >= 1);
    assert_eq!(span_page2["has_more"].as_bool(), Some(false));

    let finished_logs = run_node(
        &registry,
        mfn_server::RUN_LOGS_KIND,
        obs_cfg.clone(),
        Inputs::from([
            ("flow".into(), ValueRef::from("greeter")),
            ("run_id".into(), ValueRef::from(run_id.clone())),
            ("scope".into(), ValueRef::from("mf.workflow")),
            ("event_name".into(), ValueRef::from("mf.node.finished")),
            ("node_id".into(), ValueRef::from("params")),
            ("span_id".into(), ValueRef::from(param_span_id)),
            ("contains".into(), ValueRef::from("succeeded")),
        ]),
        &mut ctx,
    );
    assert_eq!(finished_logs["count"].as_u64(), Some(1));
    assert_eq!(
        finished_logs["logs"].as_array().unwrap()[0]["event_name"].as_str(),
        Some("mf.node.finished")
    );
    assert_eq!(
        finished_logs["logs"].as_array().unwrap()[0]["scope"].as_str(),
        Some("mf.workflow")
    );

    let err_only_logs = run_node(
        &registry,
        mfn_server::RUN_LOGS_KIND,
        obs_cfg,
        Inputs::from([
            ("run_id".into(), ValueRef::from(run_id.clone())),
            ("severity".into(), ValueRef::from("error")),
        ]),
        &mut ctx,
    );
    assert_eq!(err_only_logs["count"].as_u64(), Some(0));

    // Layer 1 lossless WebSocket OTLP replay after server restart.
    let ws_endpoint = RemoteEndpoint::parse(&restarted_base).unwrap();
    let ws = WsClientHandle::spawn(runtime.handle(), ws_endpoint, None);
    ws.subscribe_observation(
        ObservationTarget::Run {
            run_id: run_id.clone(),
        },
        true,
        None,
    );
    let mut reader: Option<mf_tui::receiver::ObservationReader> = None;
    let mut replayed_frames = 0usize;
    let mut saw_finished = false;
    let ws_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < ws_deadline && !saw_finished {
        if let Some(event) = ws.try_recv() {
            match event {
                RemoteEvent::Message(msg) => match *msg {
                    WsServerMessage::ObservationStarted {
                        run, description, ..
                    } => {
                        assert_eq!(run.run_id, run_id);
                        let desc: mf_telemetry::description::WorkflowDescription =
                            serde_json::from_value(
                                description.expect("ObservationStarted should include description"),
                            )
                            .unwrap();
                        let parsed_id =
                            mf_telemetry::identity::RunId::try_from(run.run_id.clone()).unwrap();
                        reader = Some(
                            mf_tui::receiver::ObservationReader::detached(desc, parsed_id).unwrap(),
                        );
                    }
                    WsServerMessage::ObservationFinished {
                        run_id: finished_id,
                        exit_code,
                        ..
                    } => {
                        assert_eq!(finished_id, run_id);
                        assert_eq!(exit_code, Some(0));
                        saw_finished = true;
                    }
                    _ => {}
                },
                RemoteEvent::ObservationFrame(frame) => {
                    replayed_frames += 1;
                    if let Some(obs) = &reader {
                        match frame.kind {
                            ObservationFrameKind::Logs => {
                                obs.ingest_logs_protobuf(&frame.payload).unwrap();
                            }
                            ObservationFrameKind::Traces => {
                                obs.ingest_traces_protobuf(&frame.payload).unwrap();
                            }
                        }
                    }
                }
                _ => {}
            }
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(
        saw_finished,
        "did not receive ObservationFinished during post-restart replay"
    );
    assert!(
        replayed_frames > 0,
        "expected replayed raw OTLP binary frames after restart"
    );
    let reader = reader.expect("ObservationStarted should initialize ObservationReader");
    reader.finish_with_interruption(false);
    assert!(
        !reader.trace_snapshot().rows.is_empty(),
        "detached ObservationReader should decode replayed OTLP spans"
    );

    drop(ws);
    restarted.shutdown();
}

fn write_resident_script_runner(path: &Path, script: &str) {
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
                    "mode": { "type": "string", "required": false }
                }
            },
            "stdin": {}
        }))
        .unwrap(),
    )
    .unwrap();
    runner_fixture::write(path, Some(&manifest.to_bytes().unwrap()), script);
}

#[test]
fn multi_flow_server_autostart_persists_restarts_reloads_and_compiles() {
    let root = tempfile::tempdir().unwrap();
    let state_dir = root.path().join("state");
    let always_exe = root.path().join("always-resident");
    let dynamic_exe = root.path().join("dynamic-resident");
    let required_exe = root.path().join("required-wf");
    let chat_exe = root.path().join("chat-wf");

    // Exits cleanly right away so `Always` restart policy cycles multiple times quickly.
    write_resident_script_runner(
        &always_exe,
        r#"
python3 - <<'PY'
import json
print(json.dumps({"ok": True}))
PY
"#,
    );
    // Sleeps so we can test live reload and manual cancel.
    write_resident_script_runner(
        &dynamic_exe,
        r#"
python3 - "$@" <<'PY'
import json, sys, time
print("dynamic-v1", file=sys.stderr, flush=True)
time.sleep(30)
PY
"#,
    );
    write_workflow_runner(&required_exe, "REQ");
    write_chat_runner(&chat_exe, "chat");

    let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf();
    let core_path = crates_dir.join("builtin-nodes/core");

    let cfg = MultiFlowHubConfig {
        state_dir: Some(state_dir.clone()),
        initial_flows: vec![InitialFlowSpec {
            name: "heartbeat".into(),
            kind: FlowKind::Workflow,
            executable: always_exe.clone(),
            run_options: Default::default(),
            chat_db: None,
            chat_profile: None,
            max_concurrent_runs: Some(1),
            max_active_sessions: None,
            autostart: true,
            restart_policy: RestartPolicy::Always,
        }],
        restart_initial_backoff: Duration::from_millis(20),
        restart_max_backoff: Duration::from_millis(60),
        restart_backoff_reset_after: Duration::from_secs(60),
        support_packages: local_support_packages(),
        ..Default::default()
    };

    let (server, hub) = RunningServer::start_multi_flow(
        cfg,
        BindConfig::ephemeral_loopback(),
        AuthConfig::Disabled,
    )
    .unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = server.endpoint_uri();

    // 1. CLI startup autostart flow reports autostart=true, restart_policy=always and restarts on exit 0.
    let info: FlowInfo = runtime.block_on(async {
        http.get(format!("{base}/api/v1/flows/heartbeat"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    });
    let wf_meta = info.workflow.expect("workflow metadata");
    assert!(wf_meta.autostart);
    assert_eq!(wf_meta.restart_policy, RestartPolicy::Always);

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let runs: RunsListReply = runtime.block_on(async {
            http.get(format!("{base}/api/v1/flows/heartbeat/runs"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap()
        });
        let succeeded = runs
            .runs
            .iter()
            .filter(|r| r.state == RunState::Succeeded)
            .count();
        if succeeded >= 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "expected >=2 succeeded runs for Always policy; got: {:?}",
            runs.runs
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // 2. Validation rejects invalid autostart combinations with 400 Bad Request.
    for invalid_body in [
        json!({
            "name": "bad-chat",
            "kind": "chat",
            "executable": chat_exe.display().to_string(),
            "autostart": true
        }),
        json!({
            "name": "bad-policy",
            "kind": "workflow",
            "executable": dynamic_exe.display().to_string(),
            "autostart": false,
            "restart_policy": "always"
        }),
        json!({
            "name": "missing-required-input",
            "kind": "workflow",
            "executable": required_exe.display().to_string(),
            "autostart": true
        }),
    ] {
        let status = runtime.block_on(async {
            http.post(format!("{base}/api/v1/flows"))
                .json(&invalid_body)
                .send()
                .await
                .unwrap()
                .status()
        });
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {invalid_body}");
    }

    // 3. Dynamic registration via POST /api/v1/flows launches immediately, supports reload & manual cancel.
    let dyn_resp = runtime.block_on(async {
        http.post(format!("{base}/api/v1/flows"))
            .json(&json!({
                "name": "daemon",
                "kind": "workflow",
                "executable": dynamic_exe.display().to_string(),
                "max_concurrent_runs": 1,
                "autostart": true,
                "restart_policy": "always"
            }))
            .send()
            .await
            .unwrap()
    });
    assert_eq!(dyn_resp.status(), StatusCode::CREATED);
    let dyn_info: FlowInfo = runtime.block_on(dyn_resp.json()).unwrap();
    let dyn_wf = dyn_info.workflow.expect("daemon workflow metadata");
    assert!(dyn_wf.autostart);
    assert_eq!(dyn_wf.restart_policy, RestartPolicy::Always);

    let first_run_id = {
        let runs: RunsListReply = runtime.block_on(async {
            http.get(format!("{base}/api/v1/flows/daemon/runs"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap()
        });
        assert_eq!(runs.runs.len(), 1);
        assert_eq!(runs.runs[0].state, RunState::Running);
        runs.runs[0].run_id.clone()
    };

    // Update executable on disk and reload -> cancels first run and immediately starts v2.
    write_resident_script_runner(
        &dynamic_exe,
        r#"
python3 - <<'PY'
import sys, time
print("dynamic-v2", file=sys.stderr, flush=True)
time.sleep(30)
PY
"#,
    );
    let reload_status = runtime.block_on(async {
        http.post(format!("{base}/api/v1/flows/daemon/reload"))
            .send()
            .await
            .unwrap()
            .status()
    });
    assert_eq!(reload_status, StatusCode::OK);

    let second_run_id = {
        let runs: RunsListReply = runtime.block_on(async {
            http.get(format!("{base}/api/v1/flows/daemon/runs"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap()
        });
        let first = runs
            .runs
            .iter()
            .find(|r| r.run_id == first_run_id)
            .expect("first run present");
        assert_eq!(first.state, RunState::Cancelled);
        let active: Vec<_> = runs
            .runs
            .iter()
            .filter(|r| r.state == RunState::Running)
            .collect();
        assert_eq!(active.len(), 1);
        assert_ne!(active[0].run_id, first_run_id);
        active[0].run_id.clone()
    };

    // Manual cancel stops the resident run and suppresses Always auto-restart.
    let cancel_status = runtime.block_on(async {
        http.post(format!(
            "{base}/api/v1/flows/daemon/runs/{second_run_id}/cancel"
        ))
        .send()
        .await
        .unwrap()
        .status()
    });
    assert_eq!(cancel_status, StatusCode::OK);
    let cancel_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let run: RunSummary = runtime.block_on(async {
            http.get(format!("{base}/api/v1/flows/daemon/runs/{second_run_id}"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap()
        });
        if run.state == RunState::Cancelled {
            break;
        }
        assert!(Instant::now() < cancel_deadline);
        std::thread::sleep(Duration::from_millis(15));
    }
    std::thread::sleep(Duration::from_millis(120));
    let runs_after_cancel: RunsListReply = runtime.block_on(async {
        http.get(format!("{base}/api/v1/flows/daemon/runs"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    });
    assert_eq!(
        runs_after_cancel.runs.len(),
        2,
        "manual cancel must not trigger restart under Always policy"
    );

    // 4. Dynamic compile + autostart (RestartPolicy::Never) runs once automatically.
    let inline_def = json!({
        "version": "2026-10-03",
        "dependencies": {
            "core": {
                "package": "mfn-core",
                "path": core_path
            }
        },
        "nodes": [
            {
                "id": "params",
                "kind": "builtin.parameters",
                "config": {
                    "parameters": {
                        "tag": { "type": "string" }
                    }
                }
            }
        ],
        "outputs": [
            { "name": "tag", "node": "params", "port": "tag" }
        ]
    });
    let compile_resp = runtime.block_on(async {
        http.post(format!("{base}/api/v1/flows/compile"))
            .json(&json!({
                "name": "oneshot-boot",
                "kind": "workflow",
                "definition": inline_def,
                "inputs": "{\"params.tag\":\"boot-once\"}",
                "autostart": true,
                "restart_policy": "never"
            }))
            .send()
            .await
            .unwrap()
    });
    assert_eq!(compile_resp.status(), StatusCode::CREATED);
    let compiled_info: FlowInfo = runtime.block_on(compile_resp.json()).unwrap();
    let compiled_wf = compiled_info.workflow.expect("compiled workflow info");
    assert!(compiled_wf.autostart);
    assert_eq!(compiled_wf.restart_policy, RestartPolicy::Never);

    let boot_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let runs: RunsListReply = runtime.block_on(async {
            http.get(format!("{base}/api/v1/flows/oneshot-boot/runs"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap()
        });
        if runs.runs.len() == 1 && runs.runs[0].state == RunState::Succeeded {
            break;
        }
        assert!(
            Instant::now() < boot_deadline,
            "expected compiled autostart flow to succeed once; got: {:?}",
            runs.runs
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(120));
    let oneshot_runs: RunsListReply = runtime.block_on(async {
        http.get(format!("{base}/api/v1/flows/oneshot-boot/runs"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    });
    assert_eq!(oneshot_runs.runs.len(), 1);

    // Unregister heartbeat while active/in backoff shuts down cleanly.
    let del_status = runtime.block_on(async {
        http.delete(format!("{base}/api/v1/flows/heartbeat"))
            .send()
            .await
            .unwrap()
            .status()
    });
    assert_eq!(del_status, StatusCode::OK);

    server.shutdown();
    drop(hub);

    // 5. Restart server from persisted state_dir: `daemon` and `oneshot-boot` are restored & autostarted!
    let restart_cfg = MultiFlowHubConfig {
        state_dir: Some(state_dir),
        initial_flows: vec![],
        restart_initial_backoff: Duration::from_millis(20),
        restart_max_backoff: Duration::from_millis(60),
        restart_backoff_reset_after: Duration::from_secs(60),
        support_packages: local_support_packages(),
        ..Default::default()
    };
    let (restarted, _restarted_hub) = RunningServer::start_multi_flow(
        restart_cfg,
        BindConfig::ephemeral_loopback(),
        AuthConfig::Disabled,
    )
    .unwrap();
    let base2 = restarted.endpoint_uri();

    // `daemon` must have a brand-new Running run automatically started after server restart.
    let restart_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let runs: RunsListReply = runtime.block_on(async {
            http.get(format!("{base2}/api/v1/flows/daemon/runs"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap()
        });
        if runs.runs.iter().any(|r| r.state == RunState::Running) {
            break;
        }
        assert!(
            Instant::now() < restart_deadline,
            "expected persisted autostart flow `daemon` to launch on server restart; got: {:?}",
            runs.runs
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // `oneshot-boot` also launches once automatically on restart (bringing total runs to 2).
    let oneshot_restart_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let runs: RunsListReply = runtime.block_on(async {
            http.get(format!("{base2}/api/v1/flows/oneshot-boot/runs"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap()
        });
        let succeeded = runs
            .runs
            .iter()
            .filter(|r| r.state == RunState::Succeeded)
            .count();
        if succeeded >= 2 {
            break;
        }
        assert!(
            Instant::now() < oneshot_restart_deadline,
            "expected persisted `oneshot-boot` to run again on restart; got: {:?}",
            runs.runs
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    restarted.shutdown();
}

#[test]
fn multi_flow_server_remote_tui_attach_navigates_dashboard_workflow_and_chat() {
    use nix::pty::{Winsize, openpty};
    use std::{
        io::{Read, Write},
        process::{Command, Stdio},
        thread,
    };

    let root = tempfile::tempdir().unwrap();
    let wf_exe = root.path().join("echo-wf");
    write_workflow_runner(&wf_exe, "ECHO");
    let chat_exe = compile_chat_title(root.path());
    let provider = Provider::start(vec![
        Reply::stream_text("reply:hello multi-flow"),
        Reply::text("MultiFlow Chat"),
    ]);

    let auth = AuthConfig::generate();
    let token = auth.token().unwrap().to_owned();
    let (server, _hub) = RunningServer::start_multi_flow(
        MultiFlowHubConfig {
            initial_flows: vec![
                InitialFlowSpec {
                    name: "echo".into(),
                    kind: FlowKind::Workflow,
                    executable: wf_exe,
                    run_options: Default::default(),
                    chat_db: None,
                    chat_profile: None,
                    max_concurrent_runs: Some(2),
                    max_active_sessions: None,
                    autostart: false,
                    restart_policy: RestartPolicy::Never,
                },
                InitialFlowSpec {
                    name: "assistant".into(),
                    kind: FlowKind::Chat,
                    executable: chat_exe,
                    run_options: mf_tui::run::RunOptions {
                        arguments: vec![
                            "--params.base_url".into(),
                            provider.base_url.clone().into(),
                            "--params.model".into(),
                            "fixture-model".into(),
                            "--params.api_key".into(),
                            "synthetic-key".into(),
                        ],
                        ..Default::default()
                    },
                    chat_db: None,
                    chat_profile: Some("assistant".into()),
                    max_concurrent_runs: None,
                    max_active_sessions: Some(2),
                    autostart: false,
                    restart_policy: RestartPolicy::Never,
                },
            ],
            ..Default::default()
        },
        BindConfig::ephemeral_loopback(),
        auth,
    )
    .unwrap();
    let base = server.endpoint_uri();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let http = reqwest::Client::new();

    // 1. Pre-populate a workflow run on `echo`.
    let start_reply: StartRunReply = runtime.block_on(async {
        http.post(format!("{base}/api/v1/flows/echo/runs"))
            .bearer_auth(&token)
            .json(&json!({ "inputs": { "params.message": "hello-wf" } }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    });
    let run_id = start_reply.run.run_id.clone();
    let run_short: String = run_id.chars().take(8).collect();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let summary: RunSummary = runtime.block_on(async {
            http.get(format!("{base}/api/v1/flows/echo/runs/{run_id}"))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap()
        });
        if summary.state == RunState::Succeeded {
            break;
        }
        assert!(Instant::now() < deadline, "workflow run did not finish");
        thread::sleep(Duration::from_millis(20));
    }

    // 2. Pre-populate a chat session and completed turn on `assistant`.
    let session: mf_protocol::chat::SessionInfo = runtime.block_on(async {
        http.post(format!("{base}/api/v1/flows/assistant/sessions"))
            .bearer_auth(&token)
            .json(&json!({ "title": "MultiFlow Chat" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    });
    let session_id = session.id.clone();
    let turn_status = runtime.block_on(async {
        http.post(format!(
            "{base}/api/v1/flows/assistant/sessions/{session_id}/turns"
        ))
        .bearer_auth(&token)
        .json(&json!({ "prompt": "hello multi-flow" }))
        .send()
        .await
        .unwrap()
        .status()
    });
    assert!(turn_status.is_success());
    let chat_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let snap: mf_protocol::chat::SessionSnapshot = runtime.block_on(async {
            http.get(format!("{base}/api/v1/sessions/{session_id}/state"))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap()
        });
        assert_eq!(snap.flow.as_deref(), Some("assistant"));
        if !snap.phase.running() && snap.session.next_sequence >= 2 {
            break;
        }
        assert!(Instant::now() < chat_deadline, "chat turn did not finish");
        thread::sleep(Duration::from_millis(20));
    }

    // Helper to drive `mf attach` over a real PTY with stage-based assertions.
    type PtyDriver = Box<dyn FnMut(&str, &mut std::fs::File, &mut u8) + Send>;
    let run_pty = |args: &[&str], mut driver: PtyDriver| -> (std::process::ExitStatus, String) {
        let pty = openpty(
            Some(&Winsize {
                ws_row: 30,
                ws_col: 120,
                ws_xpixel: 0,
                ws_ypixel: 0,
            }),
            None,
        )
        .unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_mf"))
            .args(args)
            .stdin(Stdio::from(pty.slave.try_clone().unwrap()))
            .stderr(Stdio::from(pty.slave.try_clone().unwrap()))
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        drop(pty.slave);

        let mut master = std::fs::File::from(pty.master);
        let reader = thread::spawn(move || {
            let mut screen = terminal::Screen::new(120, 30);
            let mut buf = [0u8; 4096];
            let mut stage = 0u8;
            let mut last = String::new();
            loop {
                match master.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(len) => {
                        screen.feed(&buf[..len]);
                        last = screen.text();
                        driver(&last, &mut master, &mut stage);
                    }
                }
            }
            (stage, last)
        });

        let wait_deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= wait_deadline {
                let _ = child.kill();
                let status = child.wait().unwrap();
                let (stage, last) = reader.join().unwrap();
                panic!(
                    "mf attach timed out at stage {stage}; last screen:\n{last}\nstatus={status}"
                );
            }
            thread::sleep(Duration::from_millis(20));
        };
        let (_stage, last) = reader.join().unwrap();
        (status, last)
    };

    // 3. Interactive Multi-Flow Dashboard -> Workflow (`echo`) -> `F` -> Dashboard -> Chat (`assistant`) -> Ctrl+F -> Dashboard -> `q`.
    let run_short_nav = run_short.clone();
    let (status, last) = run_pty(
        &["attach", &base, "--token", &token],
        Box::new(move |text, master, stage| match *stage {
            0 if text.contains("multi-flow (2 flows")
                && text.contains("assistant")
                && text.contains("echo")
                && text.contains(&run_short_nav) =>
            {
                // Move selection down from `assistant` to `echo`.
                master.write_all(b"j").unwrap();
                *stage = 1;
            }
            1 if text.contains("Kind         workflow") => {
                // Open workflow flow `echo`.
                master.write_all(b"\r").unwrap();
                *stage = 2;
            }
            2 if text.contains("flow:echo") && text.contains("[F]Flows") => {
                // Switch back to the multi-flow dashboard.
                master.write_all(b"F").unwrap();
                *stage = 3;
            }
            3 if text.contains("multi-flow (2 flows") && text.contains("Flows (2)") => {
                // Open `assistant` (first item in sorted list).
                master.write_all(b"\r").unwrap();
                *stage = 4;
            }
            4 if text.contains("flow:assistant") && text.contains("Ctrl+F flows") => {
                // Switch back to the multi-flow dashboard via Ctrl+F.
                master.write_all(&[0x06]).unwrap();
                *stage = 5;
            }
            5 if text.contains("multi-flow (2 flows") && text.contains("Flows (2)") => {
                // Detach cleanly with 'q'.
                master.write_all(b"q").unwrap();
                *stage = 6;
            }
            _ => {}
        }),
    );
    assert!(
        status.success(),
        "dashboard navigation failed: {status}\n{last}"
    );

    // 4. Direct `--run <run_id>` auto-resolves owning workflow flow `echo`.
    let run_short_direct = run_short.clone();
    let (status, last) = run_pty(
        &["attach", &base, "--token", &token, "--run", &run_id],
        Box::new(move |text, master, stage| {
            if *stage == 0 && text.contains("flow:echo") && text.contains(&run_short_direct) {
                master.write_all(b"q").unwrap();
                *stage = 1;
            }
        }),
    );
    assert!(
        status.success(),
        "direct --run attach failed: {status}\n{last}"
    );

    // 5. Direct `--session <session_id>` auto-resolves owning chat flow `assistant`.
    let (status, last) = run_pty(
        &["attach", &base, "--token", &token, "--session", &session_id],
        Box::new(move |text, master, stage| {
            if *stage == 0
                && text.contains("flow:assistant")
                && text.contains("reply:hello multi-flow")
            {
                // Detach cleanly via Ctrl+Q.
                master.write_all(&[0x11]).unwrap();
                *stage = 1;
            }
        }),
    );
    assert!(
        status.success(),
        "direct --session attach failed: {status}\n{last}"
    );

    // 6. Error handling for unknown flow and kind mismatches.
    let missing = Command::new(env!("CARGO_BIN_EXE_mf"))
        .args(["attach", &base, "--token", &token, "--flow", "missing"])
        .output()
        .unwrap();
    assert!(!missing.status.success());
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("not registered"),
        "{}",
        String::from_utf8_lossy(&missing.stderr)
    );

    let wrong_session = Command::new(env!("CARGO_BIN_EXE_mf"))
        .args([
            "attach",
            &base,
            "--token",
            &token,
            "--flow",
            "echo",
            "--session",
            &session_id,
        ])
        .output()
        .unwrap();
    assert!(!wrong_session.status.success());
    assert!(
        String::from_utf8_lossy(&wrong_session.stderr).contains("--session"),
        "{}",
        String::from_utf8_lossy(&wrong_session.stderr)
    );

    let wrong_run = Command::new(env!("CARGO_BIN_EXE_mf"))
        .args([
            "attach",
            &base,
            "--token",
            &token,
            "--flow",
            "assistant",
            "--run",
            &run_id,
        ])
        .output()
        .unwrap();
    assert!(!wrong_run.status.success());
    assert!(
        String::from_utf8_lossy(&wrong_run.stderr).contains("--run"),
        "{}",
        String::from_utf8_lossy(&wrong_run.stderr)
    );

    server.shutdown();
}

#[test]
fn multi_flow_server_broadcasts_schedule_lifecycle_events_over_websocket() {
    let root = tempfile::tempdir().unwrap();
    let wf_exe = root.path().join("echo-runner");
    write_workflow_runner(&wf_exe, "SCHED_WS");

    let cfg = MultiFlowHubConfig {
        initial_flows: vec![InitialFlowSpec {
            name: "alpha".into(),
            kind: FlowKind::Workflow,
            executable: wf_exe,
            run_options: mf_tui::run::RunOptions::default(),
            chat_db: None,
            chat_profile: None,
            max_concurrent_runs: Some(2),
            max_active_sessions: None,
            autostart: false,
            restart_policy: RestartPolicy::Never,
        }],
        ..Default::default()
    };
    let token = "sched-ws-token".to_owned();
    let (server, _hub) = RunningServer::start_multi_flow(
        cfg,
        BindConfig::ephemeral_loopback(),
        AuthConfig::Token(token.clone()),
    )
    .unwrap();
    let base = server.endpoint_uri();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let endpoint = RemoteEndpoint::parse(&base).unwrap();
    let http = mf_tui::remote::HttpClient::new(endpoint.clone(), Some(token.clone())).unwrap();
    let ws = WsClientHandle::spawn(runtime.handle(), endpoint, Some(token));
    let connect_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(RemoteEvent::Message(msg)) = ws.try_recv()
            && matches!(*msg, WsServerMessage::Welcome { .. })
        {
            break;
        }
        assert!(
            Instant::now() < connect_deadline,
            "timed out waiting for WebSocket Welcome"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Create an enabled one-shot schedule that fires almost immediately, then update and delete it.
    let created = runtime
        .block_on(
            http.create_schedule(&mf_protocol::schedules::CreateScheduleRequest {
                flow: Some("alpha".into()),
                name: Some("WS event check".into()),
                expr: "@daily 09:00".into(),
                timezone: Some("UTC".into()),
                enabled: true,
                inputs: None,
                prompt: None,
                session_id: None,
                queue_if_busy: false,
            }),
        )
        .unwrap();

    let updated = runtime
        .block_on(http.update_schedule(
            &created.id,
            &mf_protocol::schedules::UpdateScheduleRequest {
                enabled: Some(false),
                ..Default::default()
            },
        ))
        .unwrap();
    assert!(!updated.enabled);

    let deleted = runtime.block_on(http.delete_schedule(&created.id)).unwrap();
    assert!(deleted.removed);

    let mut saw_created = false;
    let mut saw_updated = false;
    let mut saw_deleted = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !(saw_created && saw_updated && saw_deleted) {
        if let Some(RemoteEvent::Message(msg)) = ws.try_recv() {
            match *msg {
                WsServerMessage::GlobalEvent {
                    event: GlobalEvent::ScheduleCreated { schedule },
                } if schedule.id == created.id => saw_created = true,
                WsServerMessage::GlobalEvent {
                    event: GlobalEvent::ScheduleUpdated { schedule },
                } if schedule.id == created.id && !schedule.enabled => saw_updated = true,
                WsServerMessage::GlobalEvent {
                    event: GlobalEvent::ScheduleDeleted { id, flow },
                } if id == created.id && flow == "alpha" => saw_deleted = true,
                _ => {}
            }
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(saw_created, "expected GlobalEvent::ScheduleCreated");
    assert!(saw_updated, "expected GlobalEvent::ScheduleUpdated");
    assert!(saw_deleted, "expected GlobalEvent::ScheduleDeleted");

    drop(ws);
    server.shutdown();
}

trait FutureExt: Sized {
    fn into_future_block<T>(self, rt: &tokio::runtime::Runtime) -> T
    where
        Self: std::future::Future<Output = Result<T, reqwest::Error>>,
    {
        rt.block_on(self).unwrap()
    }
}

impl<F> FutureExt for F {}
