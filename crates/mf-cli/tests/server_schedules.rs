#![cfg(unix)]

#[path = "support/runner_fixture.rs"]
mod runner_fixture;

use mf_cli::server::{
    BindConfig, RunningServer,
    auth::AuthConfig,
    chat_hub::ChatHubConfig,
    multi_flow_hub::{InitialFlowSpec, MultiFlowHubConfig},
    workflow_hub::WorkflowHubConfig,
};
use mf_protocol::{
    ErrorCode, ErrorReply,
    chat::{DisplayMessageDto, DisplayPageReply, SessionInfo, SessionSnapshot},
    flows::FlowKind,
    schedules::{
        DeleteScheduleReply, ScheduleDispatchStatus, ScheduleInfo, ScheduleListReply,
        ScheduleState, ScheduleTarget,
    },
    workflow::{RestartPolicy, RunState, RunSummary, StartRunReply},
};
use mf_runtime::{
    CompiledGraph, ExecutionContext, Inputs, NodeRegistry, ValueRef, ValueType, WorkflowManifest,
};
use mf_tui::{chat::ChatOptions, run::RunOptions};
use mfn_server as _;
use reqwest::StatusCode;
use serde_json::json;
use std::{
    path::Path,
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

fn wait_until<T>(timeout: Duration, mut poll: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = poll() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for condition");
        std::thread::sleep(Duration::from_millis(40));
    }
}

#[test]
fn multi_flow_schedules_crud_pause_resume_dispatch_backoff_and_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let wf_exe = dir.path().join("wf-runner");
    let chat_exe = dir.path().join("chat-runner");
    let state_dir = dir.path().join("state");
    write_workflow_runner(&wf_exe, "wf");
    write_chat_runner(&chat_exe, "bot");

    let start_server = |include_initial: bool| {
        let initial_flows = if include_initial {
            vec![
                InitialFlowSpec {
                    name: "worker".into(),
                    kind: FlowKind::Workflow,
                    executable: wf_exe.clone(),
                    run_options: RunOptions::default(),
                    chat_db: None,
                    chat_profile: None,
                    max_concurrent_runs: Some(1),
                    max_active_sessions: None,
                    autostart: false,
                    restart_policy: RestartPolicy::Never,
                },
                InitialFlowSpec {
                    name: "assistant".into(),
                    kind: FlowKind::Chat,
                    executable: chat_exe.clone(),
                    run_options: RunOptions::default(),
                    chat_db: None,
                    chat_profile: None,
                    max_concurrent_runs: None,
                    max_active_sessions: None,
                    autostart: false,
                    restart_policy: RestartPolicy::Never,
                },
            ]
        } else {
            Vec::new()
        };
        RunningServer::start_multi_flow(
            MultiFlowHubConfig {
                state_dir: Some(state_dir.clone()),
                initial_flows,
                ..MultiFlowHubConfig::default()
            },
            BindConfig::ephemeral_loopback(),
            AuthConfig::Disabled,
        )
        .unwrap()
    };

    let (server, hub) = start_server(true);
    let base = format!("http://{}", server.tcp_addr().unwrap());
    let http = reqwest::blocking::Client::new();

    // Validation errors: missing flow with multiple flows registered, invalid expr, payload mismatch.
    let ambig = http
        .post(format!("{base}/api/v1/schedules"))
        .json(&json!({"expr": "@daily"}))
        .send()
        .unwrap();
    assert_eq!(ambig.status(), StatusCode::BAD_REQUEST);

    let bad_expr = http
        .post(format!("{base}/api/v1/flows/worker/schedules"))
        .json(&json!({"expr": "~ 9 * * * +30m"}))
        .send()
        .unwrap();
    assert_eq!(bad_expr.status(), StatusCode::BAD_REQUEST);
    let err: ErrorReply = bad_expr.json().unwrap();
    assert_eq!(err.code, ErrorCode::BadRequest);

    let mismatch_flow = http
        .post(format!("{base}/api/v1/flows/worker/schedules"))
        .json(&json!({"flow": "assistant", "expr": "@daily"}))
        .send()
        .unwrap();
    assert_eq!(mismatch_flow.status(), StatusCode::BAD_REQUEST);

    let wf_with_prompt = http
        .post(format!("{base}/api/v1/flows/worker/schedules"))
        .json(&json!({"expr": "@daily", "prompt": "nope"}))
        .send()
        .unwrap();
    assert_eq!(wf_with_prompt.status(), StatusCode::BAD_REQUEST);

    let chat_missing_prompt = http
        .post(format!("{base}/api/v1/flows/assistant/schedules"))
        .json(&json!({"expr": "@daily"}))
        .send()
        .unwrap();
    assert_eq!(chat_missing_prompt.status(), StatusCode::BAD_REQUEST);

    let chat_with_inputs = http
        .post(format!("{base}/api/v1/flows/assistant/schedules"))
        .json(&json!({"expr": "@daily", "prompt": "hi", "inputs": {"a": 1}}))
        .send()
        .unwrap();
    assert_eq!(chat_with_inputs.status(), StatusCode::BAD_REQUEST);

    // 1. Create a paused workflow schedule (`enabled: false`), verify it stays paused and does not fire.
    let paused: ScheduleInfo = http
        .post(format!("{base}/api/v1/flows/worker/schedules"))
        .json(&json!({
            "name": "Paused job",
            "expr": "@every 1s",
            "enabled": false,
            "inputs": { "params.message": "initial" }
        }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(!paused.enabled);
    assert_eq!(paused.state, ScheduleState::Paused);
    assert!(paused.planned_fire_at_ms.is_none());

    // List filters (`enabled=false` vs `enabled=true`).
    let list_paused: ScheduleListReply = http
        .get(format!(
            "{base}/api/v1/flows/worker/schedules?enabled=false"
        ))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(list_paused.schedules.len(), 1);
    assert_eq!(list_paused.schedules[0].id, paused.id);

    let list_enabled: ScheduleListReply = http
        .get(format!("{base}/api/v1/schedules?enabled=true"))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(list_enabled.schedules.is_empty());

    // Update inputs while paused -> remains paused; then resume (`enabled: true`) -> fires!
    let updated_paused: ScheduleInfo = http
        .patch(format!(
            "{base}/api/v1/flows/worker/schedules/{}",
            paused.id
        ))
        .json(&json!({
            "inputs": { "params.message": "after-resume" }
        }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(updated_paused.state, ScheduleState::Paused);

    let resumed: ScheduleInfo = http
        .patch(format!("{base}/api/v1/schedules/{}", paused.id))
        .json(&json!({ "enabled": true }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(resumed.enabled);
    assert_eq!(resumed.state, ScheduleState::Active);
    assert!(resumed.planned_fire_at_ms.is_some());

    // Wait for at least one dispatched run, then pause again.
    let fired: ScheduleInfo = wait_until(Duration::from_secs(5), || {
        let info: ScheduleInfo = http
            .get(format!("{base}/api/v1/schedules/{}", paused.id))
            .send()
            .unwrap()
            .json()
            .unwrap();
        (info.run_count >= 1).then_some(info)
    });
    assert_eq!(fired.last_status, Some(ScheduleDispatchStatus::Dispatched));
    let run_id = fired.last_run_id.clone().expect("last_run_id populated");

    // Verify the dispatched workflow run succeeded via the standard run endpoint.
    let run_summary: RunSummary = wait_until(Duration::from_secs(5), || {
        let r: RunSummary = http
            .get(format!("{base}/api/v1/runs/{run_id}"))
            .send()
            .unwrap()
            .json()
            .unwrap();
        r.state.is_terminal().then_some(r)
    });
    assert_eq!(run_summary.state, RunState::Succeeded);

    // Pause the recurring schedule so it stops firing during subsequent tests.
    let re_paused: ScheduleInfo = http
        .patch(format!(
            "{base}/api/v1/flows/worker/schedules/{}",
            paused.id
        ))
        .json(&json!({ "enabled": false }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(re_paused.state, ScheduleState::Paused);
    assert!(re_paused.planned_fire_at_ms.is_none());

    // 2. Fuzzy in-window busy backoff: hold worker's single slot for 1.2s while `@in 1s..4s` fires.
    let blocking_run: StartRunReply = http
        .post(format!("{base}/api/v1/flows/worker/runs"))
        .json(&json!({
            "inputs": { "params.message": "blocker", "params.sleep_ms": 1200 }
        }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(blocking_run.run.state, RunState::Running);

    let fuzzy_one_shot: ScheduleInfo = http
        .post(format!("{base}/api/v1/schedules"))
        .json(&json!({
            "flow": "worker",
            "name": "Deferred one-shot",
            "expr": "@in 1s..4s",
            "inputs": { "params.message": "after-blocker" }
        }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(fuzzy_one_shot.state, ScheduleState::Active);

    let completed: ScheduleInfo = wait_until(Duration::from_secs(7), || {
        let info: ScheduleInfo = http
            .get(format!(
                "{base}/api/v1/flows/worker/schedules/{}",
                fuzzy_one_shot.id
            ))
            .send()
            .unwrap()
            .json()
            .unwrap();
        (info.state == ScheduleState::Completed).then_some(info)
    });
    assert_eq!(completed.run_count, 1);
    assert_eq!(
        completed.last_status,
        Some(ScheduleDispatchStatus::Dispatched)
    );

    // Re-enabling a completed one-shot without updating `expr` must fail with 400.
    let bad_reenable = http
        .patch(format!("{base}/api/v1/schedules/{}", completed.id))
        .json(&json!({ "enabled": true }))
        .send()
        .unwrap();
    assert_eq!(bad_reenable.status(), StatusCode::BAD_REQUEST);

    // 3. Chat flow schedule (auto-creating a session and submitting a prompt).
    let chat_sched: ScheduleInfo = http
        .post(format!("{base}/api/v1/flows/assistant/schedules"))
        .json(&json!({
            "name": "Daily digest",
            "expr": "@in 1s",
            "prompt": "ping from scheduler"
        }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(matches!(chat_sched.target, ScheduleTarget::Chat { .. }));

    let chat_done: ScheduleInfo = wait_until(Duration::from_secs(6), || {
        let info: ScheduleInfo = http
            .get(format!("{base}/api/v1/schedules/{}", chat_sched.id))
            .send()
            .unwrap()
            .json()
            .unwrap();
        (info.state == ScheduleState::Completed).then_some(info)
    });
    assert_eq!(
        chat_done.last_status,
        Some(ScheduleDispatchStatus::Dispatched)
    );
    let session_id = chat_done.last_session_id.clone().expect("session created");
    assert!(chat_done.last_turn_id.is_some());

    // Wait for the scheduled chat turn to finish and verify the scheduled prompt was recorded.
    let snap: SessionSnapshot = wait_until(Duration::from_secs(6), || {
        let s: SessionSnapshot = http
            .get(format!(
                "{base}/api/v1/flows/assistant/sessions/{session_id}/state"
            ))
            .send()
            .unwrap()
            .json()
            .unwrap();
        (!s.phase.running()).then_some(s)
    });
    assert_eq!(snap.session.title, "Daily digest");
    let page: DisplayPageReply = http
        .get(format!(
            "{base}/api/v1/flows/assistant/sessions/{session_id}/messages?start=0&end=10"
        ))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(
        page.messages.iter().any(|m| matches!(
            &m.message,
            DisplayMessageDto::User { content, .. } if content == "ping from scheduler"
        )),
        "snap={snap:?}\npage={page:?}"
    );

    // Chat schedule targeting an existing session + PATCH updating prompt & queue_if_busy.
    let sess: SessionInfo = http
        .post(format!("{base}/api/v1/flows/assistant/sessions"))
        .json(&json!({"title": "Existing"}))
        .send()
        .unwrap()
        .json()
        .unwrap();
    let chat_existing: ScheduleInfo = http
        .post(format!("{base}/api/v1/flows/assistant/schedules"))
        .json(&json!({
            "expr": "@daily 09:00..11:00",
            "timezone": "Asia/Shanghai",
            "prompt": "old",
            "session_id": sess.id,
            "queue_if_busy": false
        }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    let chat_patched: ScheduleInfo = http
        .patch(format!(
            "{base}/api/v1/flows/assistant/schedules/{}",
            chat_existing.id
        ))
        .json(&json!({
            "prompt": "new prompt",
            "queue_if_busy": true,
            "session_id": ""
        }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(
        chat_patched.target,
        ScheduleTarget::Chat {
            prompt: "new prompt".into(),
            session_id: None,
            queue_if_busy: true,
        }
    );

    // Wrong flow scope returns 404.
    let wrong_scope = http
        .get(format!(
            "{base}/api/v1/flows/worker/schedules/{}",
            chat_existing.id
        ))
        .send()
        .unwrap();
    assert_eq!(wrong_scope.status(), StatusCode::NOT_FOUND);

    // Delete completed one-shot schedule.
    let deleted: DeleteScheduleReply = http
        .delete(format!("{base}/api/v1/schedules/{}", completed.id))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(deleted.removed);
    assert_eq!(
        http.get(format!("{base}/api/v1/schedules/{}", completed.id))
            .send()
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // 4. Persistence across server restart.
    let planned_before = chat_patched.planned_fire_at_ms;
    server.shutdown();
    drop(hub);

    let (restarted, _hub2) = start_server(false);
    let base2 = format!("http://{}", restarted.tcp_addr().unwrap());
    let restored: ScheduleInfo = http
        .get(format!("{base2}/api/v1/schedules/{}", chat_existing.id))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(restored.planned_fire_at_ms, planned_before);
    assert_eq!(restored.state, ScheduleState::Active);

    let restored_paused: ScheduleInfo = http
        .get(format!("{base2}/api/v1/schedules/{}", paused.id))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(restored_paused.state, ScheduleState::Paused);
    assert!(!restored_paused.enabled);

    // Delete via flow-scoped route.
    let del_flow: DeleteScheduleReply = http
        .delete(format!(
            "{base2}/api/v1/flows/assistant/schedules/{}",
            chat_existing.id
        ))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(del_flow.removed);

    restarted.shutdown();
}

#[test]
fn single_flow_workflow_and_chat_servers_support_top_level_schedules() {
    let dir = tempfile::tempdir().unwrap();
    let wf_exe = dir.path().join("single-wf");
    let chat_exe = dir.path().join("single-chat");
    write_workflow_runner(&wf_exe, "single");
    write_chat_runner(&chat_exe, "single-bot");

    let http = reqwest::blocking::Client::new();

    // Single workflow server (`mf run <exe> --serve`).
    let (wf_server, _wf_hub) = RunningServer::start_workflow(
        WorkflowHubConfig::new(wf_exe, RunOptions::default()),
        BindConfig::ephemeral_loopback(),
        AuthConfig::Disabled,
    )
    .unwrap();
    let wf_base = format!("http://{}", wf_server.tcp_addr().unwrap());
    let created: ScheduleInfo = http
        .post(format!("{wf_base}/api/v1/schedules"))
        .json(&json!({
            "expr": "@in 1s",
            "inputs": { "params.message": "solo" }
        }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    let done: ScheduleInfo = wait_until(Duration::from_secs(5), || {
        let info: ScheduleInfo = http
            .get(format!("{wf_base}/api/v1/schedules/{}", created.id))
            .send()
            .unwrap()
            .json()
            .unwrap();
        (info.state == ScheduleState::Completed).then_some(info)
    });
    assert_eq!(done.run_count, 1);
    wf_server.shutdown();

    // Single chat server (`mf run <exe> --chat --serve`).
    let chat_opts = ChatOptions {
        database_path: dir.path().join("chat.sqlite"),
        profile: "default".into(),
        run: RunOptions::default(),
    };
    let (chat_server, _chat_hub) = RunningServer::start_chat(
        ChatHubConfig::new(chat_exe, chat_opts),
        BindConfig::ephemeral_loopback(),
        AuthConfig::Disabled,
        None,
    )
    .unwrap();
    let chat_base = format!("http://{}", chat_server.tcp_addr().unwrap());
    let created_chat: ScheduleInfo = http
        .post(format!("{chat_base}/api/v1/schedules"))
        .json(&json!({
            "expr": "@in 1s",
            "prompt": "hello solo chat"
        }))
        .send()
        .unwrap()
        .json()
        .unwrap();
    let done_chat: ScheduleInfo = wait_until(Duration::from_secs(5), || {
        let info: ScheduleInfo = http
            .get(format!("{chat_base}/api/v1/schedules/{}", created_chat.id))
            .send()
            .unwrap()
            .json()
            .unwrap();
        (info.state == ScheduleState::Completed).then_some(info)
    });
    assert_eq!(done_chat.run_count, 1);
    assert!(done_chat.last_session_id.is_some());
    chat_server.shutdown();
}

#[test]
fn mfn_server_schedule_nodes_manage_schedules_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let wf_exe = dir.path().join("node-wf");
    write_workflow_runner(&wf_exe, "node-wf");

    let (server, _hub) = RunningServer::start_multi_flow(
        MultiFlowHubConfig {
            state_dir: None,
            initial_flows: vec![InitialFlowSpec {
                name: "worker".into(),
                kind: FlowKind::Workflow,
                executable: wf_exe,
                run_options: RunOptions::default(),
                chat_db: None,
                chat_profile: None,
                max_concurrent_runs: Some(2),
                max_active_sessions: None,
                autostart: false,
                restart_policy: RestartPolicy::Never,
            }],
            ..MultiFlowHubConfig::default()
        },
        BindConfig::ephemeral_loopback(),
        AuthConfig::Disabled,
    )
    .unwrap();

    let registry = NodeRegistry::from_inventory().unwrap();
    let mut ctx = ExecutionContext::default();
    let cfg = json!({
        "endpoint": format!("http://{}", server.tcp_addr().unwrap()),
        "flow": "worker"
    });

    let exec = |kind: &str, inputs: Inputs, ctx: &mut ExecutionContext| {
        registry
            .get(kind)
            .unwrap()
            .instantiate(cfg.clone())
            .unwrap()
            .execution
            .as_task_node()
            .unwrap()
            .execute(inputs, ctx)
            .unwrap()
            .outputs
    };

    // Create paused via `builtin.server.schedule_create`.
    let created = exec(
        mfn_server::SCHEDULE_CREATE_KIND,
        Inputs::from([
            ("name".into(), ValueRef::from("Via node")),
            ("expr".into(), ValueRef::from("@in 1s")),
            ("enabled".into(), ValueRef::from(false)),
            (
                "inputs".into(),
                ValueRef::from(json!({"params.message": "from-tool-node"})),
            ),
        ]),
        &mut ctx,
    );
    let schedule_id = created["schedule_id"].as_str().unwrap().to_owned();
    assert_eq!(created["state"].as_str(), Some("paused"));
    assert_eq!(created["enabled"].as_bool(), Some(false));

    // List paused schedules via `builtin.server.schedule_list`.
    let listed = exec(
        mfn_server::SCHEDULE_LIST_KIND,
        Inputs::from([("enabled".into(), ValueRef::from(false))]),
        &mut ctx,
    );
    assert_eq!(listed["schedules"].as_array().unwrap().len(), 1);

    // Enable via `builtin.server.schedule_update` and wait for completion via `schedule_get`.
    let resumed = exec(
        mfn_server::SCHEDULE_UPDATE_KIND,
        Inputs::from([
            ("schedule_id".into(), ValueRef::from(schedule_id.as_str())),
            ("expr".into(), ValueRef::from("@in 1s")),
            ("enabled".into(), ValueRef::from(true)),
        ]),
        &mut ctx,
    );
    assert_eq!(resumed["state"].as_str(), Some("active"));

    let completed = wait_until(Duration::from_secs(5), || {
        let got = exec(
            mfn_server::SCHEDULE_GET_KIND,
            Inputs::from([("schedule_id".into(), ValueRef::from(schedule_id.as_str()))]),
            &mut ctx,
        );
        (got["state"].as_str() == Some("completed")).then_some(got)
    });
    assert_eq!(completed["last_status"].as_str(), Some("dispatched"));
    assert_eq!(completed["run_count"].as_u64(), Some(1));
    assert!(completed["last_run_id"].as_str().is_some());

    // Delete via `builtin.server.schedule_delete`.
    let deleted = exec(
        mfn_server::SCHEDULE_DELETE_KIND,
        Inputs::from([("schedule_id".into(), ValueRef::from(schedule_id.as_str()))]),
        &mut ctx,
    );
    assert_eq!(deleted["removed"].as_bool(), Some(true));

    server.shutdown();
}
