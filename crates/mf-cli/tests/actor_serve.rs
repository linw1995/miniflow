#![cfg(unix)]

use mf_cli::server::multi_flow_hub::{MultiFlowHub, MultiFlowHubConfig};
use mf_compiler::{CompileMode as CompilerMode, SupportPackages};
use mf_protocol::{
    flows::{CompileFlowRequest, CompileMode, FlowKind},
    workflow::{RunState, StartRunRequest},
};
use std::{
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_owned()
}

fn wait_for_run_output(hub: &MultiFlowHub, run_id: &str) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let summary = hub.get_run(run_id).expect("get run summary");
        if summary.state.is_terminal() {
            assert_eq!(
                summary.state,
                RunState::Succeeded,
                "run failed: error={:?}",
                summary.error
            );
            let output = hub.get_run_output(run_id).expect("get run output");
            return serde_json::from_str(&output.stdout).expect("JSON stdout");
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for run {run_id}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn multi_flow_server_compiles_in_actor_mode_and_shares_warm_resident_actor() {
    let workspace = tempfile::tempdir().unwrap();
    let actor_cache = workspace.path().join("actors");
    let thin_cache = workspace.path().join("thin");
    // Isolate caches so this test never collides with user caches.
    unsafe {
        std::env::set_var(mf_compiler::ACTOR_CACHE_DIR_ENV, &actor_cache);
        std::env::set_var(mf_compiler::THIN_RUNNER_CACHE_DIR_ENV, &thin_cache);
    }

    let hub = MultiFlowHub::open(MultiFlowHubConfig {
        state_dir: Some(workspace.path().join("state")),
        support_packages: SupportPackages::Local {
            crates_dir: repo_root().join("crates"),
        },
        default_compile_mode: CompilerMode::Actor,
        ..Default::default()
    })
    .expect("open multi-flow hub");

    let mk_req = |name: &str, rel_def: &str, mode: Option<CompileMode>| CompileFlowRequest {
        name: name.into(),
        kind: FlowKind::Workflow,
        definition_path: Some(repo_root().join(rel_def).to_string_lossy().into_owned()),
        definition: None,
        output: None,
        build_dir: None,
        locked: false,
        telemetry: false,
        mode,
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

    // Compile first flow using explicit `mode: Some(CompileMode::Actor)`.
    hub.compile_and_register_flow(mk_req(
        "cel",
        "examples/cel-scalar.json",
        Some(CompileMode::Actor),
    ))
    .expect("compile cel flow in actor mode");

    // Compile second flow omitting `mode` so it inherits server's `default_compile_mode = Actor`
    // and reuses both the cached mfn-code Actor binary and the shared Thin Runner cache.
    hub.compile_and_register_flow(mk_req("loop_demo", "examples/loop.json", None))
        .expect("compile loop flow in actor mode");

    // Run both flows through the MultiFlowHub and verify they share ONE warm resident `mfn-code` Actor.
    let run1 = hub
        .start_flow_run("cel", StartRunRequest::default())
        .expect("start cel run");
    assert_eq!(
        wait_for_run_output(&hub, &run1.run_id),
        serde_json::json!({"doubled": 42})
    );

    let actors_after_first = hub.actor_hub().list_actors();
    assert_eq!(actors_after_first.len(), 1);
    assert_eq!(actors_after_first[0].package, "mfn-code");
    let first_socket = actors_after_first[0].socket_path.clone();

    let run2 = hub
        .start_flow_run("loop_demo", StartRunRequest::default())
        .expect("start loop run");
    assert_eq!(
        wait_for_run_output(&hub, &run2.run_id),
        serde_json::json!({"count": 3})
    );

    // Same resident mfn-code Actor process (same socket, 0 restarts) served both independent flows!
    let actors_after_second = hub.actor_hub().list_actors();
    assert_eq!(actors_after_second.len(), 1);
    assert_eq!(actors_after_second[0].socket_path, first_socket);
    assert_eq!(actors_after_second[0].restarts, 0);

    hub.shutdown();
    assert!(hub.actor_hub().list_actors().is_empty());
}
