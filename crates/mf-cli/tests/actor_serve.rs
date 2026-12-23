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
    assert_eq!(format!("{:?}", hub.actor_hub()), "ActorHub");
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

    // Preserve executed instrumented Actor and Thin Runner binaries for grcov before tempdir drops.
    if let Some(coverage) = std::env::var_os("MF_COVERAGE_BINARIES_DIR") {
        let coverage = Path::new(&coverage);
        for actor in mf_compiler::list_cached_actors(Some(&actor_cache)).unwrap() {
            std::fs::copy(
                &actor.binary_path,
                coverage.join(format!("mf-actor-serve-{}", actor.package)),
            )
            .unwrap();
        }
        for name in ["cel", "loop_demo"] {
            let info = hub.get_flow(name).expect("get compiled flow info");
            std::fs::copy(
                &info.executable,
                coverage.join(format!("mf-actor-serve-{name}")),
            )
            .unwrap();
        }
    }

    hub.shutdown();
    assert!(hub.actor_hub().list_actors().is_empty());
}

#[test]
fn cli_actor_list_clean_and_bundle_actors_validation() {
    let mf_bin = env!("CARGO_BIN_EXE_mf");
    let workspace = tempfile::tempdir().unwrap();
    let cache = workspace.path().join("actors");

    // 1. `--bundle-actors` without `--mode actor` is rejected immediately.
    let invalid = std::process::Command::new(mf_bin)
        .args([
            "compile",
            repo_root()
                .join("examples/cel-scalar.json")
                .to_str()
                .unwrap(),
            "--output",
            workspace.path().join("bad-out").to_str().unwrap(),
            "--mode",
            "static",
            "--bundle-actors",
        ])
        .output()
        .expect("run mf compile with invalid bundle-actors");
    assert!(!invalid.status.success());
    assert!(
        String::from_utf8_lossy(&invalid.stderr).contains("--bundle-actors requires --mode actor"),
        "stderr: {}",
        String::from_utf8_lossy(&invalid.stderr)
    );

    // 2. `mf actor list` on an empty override cache prints the empty message.
    let empty_list = std::process::Command::new(mf_bin)
        .args(["actor", "list"])
        .env(mf_compiler::ACTOR_CACHE_DIR_ENV, &cache)
        .output()
        .expect("run mf actor list");
    assert!(empty_list.status.success());
    assert!(
        String::from_utf8_lossy(&empty_list.stdout).contains("no cached Node Actors"),
        "stdout: {}",
        String::from_utf8_lossy(&empty_list.stdout)
    );

    // 3. Populate one cached actor entry, list it, then clean it.
    let entry_dir = cache.join("deadbeef0011223344556677");
    std::fs::create_dir_all(&entry_dir).unwrap();
    std::fs::write(entry_dir.join("mf-actor-demo"), b"dummy-actor-binary").unwrap();
    std::fs::write(
        entry_dir.join(".mf-actor.json"),
        serde_json::json!({
            "package": "demo",
            "fingerprint": "deadbeef0011223344556677",
            "runtime_version": mf_runtime::actor::runtime_version(),
            "kinds": ["demo.op"]
        })
        .to_string(),
    )
    .unwrap();

    let populated = std::process::Command::new(mf_bin)
        .args(["actor", "list"])
        .env(mf_compiler::ACTOR_CACHE_DIR_ENV, &cache)
        .output()
        .expect("run mf actor list populated");
    assert!(populated.status.success());
    let stdout = String::from_utf8_lossy(&populated.stdout);
    assert!(
        stdout.contains("[override] demo (deadbeef0011223344556677)"),
        "{stdout}"
    );
    assert!(stdout.contains("kinds=[demo.op]"), "{stdout}");

    let cleaned = std::process::Command::new(mf_bin)
        .args(["actor", "clean"])
        .env(mf_compiler::ACTOR_CACHE_DIR_ENV, &cache)
        .output()
        .expect("run mf actor clean");
    assert!(cleaned.status.success());
    assert!(
        String::from_utf8_lossy(&cleaned.stdout).contains("removed 1 cached Node Actor(s)"),
        "stdout: {}",
        String::from_utf8_lossy(&cleaned.stdout)
    );

    // 4. Exercise default scope discovery (local workspace + global user cache without override env).
    let fake_home = workspace.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();
    let default_scopes = std::process::Command::new(mf_bin)
        .args(["actor", "list"])
        .env_remove(mf_compiler::ACTOR_CACHE_DIR_ENV)
        .env("HOME", &fake_home)
        .env("XDG_CACHE_HOME", fake_home.join(".cache"))
        .output()
        .expect("run mf actor list default scopes");
    assert!(default_scopes.status.success());
}
