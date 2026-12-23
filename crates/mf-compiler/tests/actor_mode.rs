#![cfg(all(feature = "actor", unix))]

use mf_compiler::{
    ActorCompileOptions, CompileMode, CompileRequest, RunnerOptions, SupportPackages,
    compile_project_with_mode, compile_project_with_options, list_cached_actors,
};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_owned()
}

fn local_support() -> SupportPackages {
    SupportPackages::Local {
        crates_dir: repo_root().join("crates"),
    }
}

fn run_json(exe: &Path, args: &[&str]) -> Value {
    let output = Command::new(exe)
        .args(args)
        .output()
        .expect("run compiled workflow");
    assert!(
        output.status.success(),
        "workflow {:?} failed: stderr={}",
        exe,
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("valid JSON output")
}

#[test]
fn actor_mode_matches_static_mode_and_supports_bundle_and_isolated_node() {
    let workspace = tempfile::tempdir().unwrap();
    let actor_cache = workspace.path().join("actors-cache");
    let thin_cache = workspace.path().join("thin-cache");
    let support = local_support();

    let actor_opts = ActorCompileOptions {
        bundle_actors: true,
        actor_cache_dir: Some(actor_cache.clone()),
        thin_runner_cache_dir: Some(thin_cache.clone()),
        register_core: Some(mfn_core::register_into),
    };

    // 1. Compile cel-scalar (mfn-core inline + mfn-code as Node Actor) and verify parity with static mode.
    let cel_def = repo_root().join("examples/cel-scalar.json");
    let cel_actor_exe = workspace.path().join("cel-scalar-actor");
    compile_project_with_mode(
        &CompileRequest {
            definition: &cel_def,
            output: &cel_actor_exe,
            locked: false,
            build_dir: None,
            support: &support,
        },
        &RunnerOptions { telemetry: false },
        CompileMode::Actor,
        &actor_opts,
    )
    .expect("compile cel-scalar in actor mode");

    assert_eq!(
        run_json(&cel_actor_exe, &[]),
        serde_json::json!({"doubled": 42})
    );

    // Verify isolated `--node` execution works identically in actor mode.
    assert_eq!(
        run_json(
            &cel_actor_exe,
            &["--node", "transform", "--transform.amount", "30"]
        ),
        serde_json::json!({"doubled": 60})
    );

    // Verify `--bundle-actors` placed the actor binary adjacent to the Thin Runner and works even if cache is deleted!
    let bundled_dir = workspace.path().join("cel-scalar-actor.actors");
    assert!(
        bundled_dir.is_dir(),
        "expected adjacent .actors bundle directory"
    );
    let cached = list_cached_actors(Some(&actor_cache)).unwrap();
    assert_eq!(cached.len(), 1);
    assert_eq!(cached[0].package, "mfn-code");
    assert!(cached[0].kinds.contains(&"builtin.code".to_owned()));

    // 2. Compile a second workflow (loop.json: Loop subgraph in mfn-core + builtin.code in mfn-code Actor)
    //    reusing BOTH the cached mfn-code Node Actor AND the shared Thin Runner Cargo target!
    let loop_def = repo_root().join("examples/loop.json");
    let loop_actor_exe = workspace.path().join("loop-actor");
    let loop_started = std::time::Instant::now();
    compile_project_with_mode(
        &CompileRequest {
            definition: &loop_def,
            output: &loop_actor_exe,
            locked: false,
            build_dir: None,
            support: &support,
        },
        &RunnerOptions { telemetry: false },
        CompileMode::Actor,
        &ActorCompileOptions {
            bundle_actors: false,
            actor_cache_dir: Some(actor_cache.clone()),
            thin_runner_cache_dir: Some(thin_cache.clone()),
            register_core: Some(mfn_core::register_into),
        },
    )
    .expect("compile loop in actor mode");
    let warm_elapsed = loop_started.elapsed();
    eprintln!(
        "warm actor compile of loop.json took {:.2}s",
        warm_elapsed.as_secs_f64()
    );

    assert_eq!(
        run_json(&loop_actor_exe, &[]),
        serde_json::json!({"count": 3})
    );

    // 3. Compile a streaming workflow (stream-batch.json: readline + batch + code) in actor mode!
    let stream_def = repo_root().join("examples/stream-batch.json");
    let stream_actor_exe = workspace.path().join("stream-batch-actor");
    compile_project_with_mode(
        &CompileRequest {
            definition: &stream_def,
            output: &stream_actor_exe,
            locked: false,
            build_dir: None,
            support: &support,
        },
        &RunnerOptions { telemetry: false },
        CompileMode::Actor,
        &ActorCompileOptions {
            bundle_actors: false,
            actor_cache_dir: Some(actor_cache.clone()),
            thin_runner_cache_dir: Some(thin_cache.clone()),
            register_core: Some(mfn_core::register_into),
        },
    )
    .expect("compile stream-batch in actor mode");
    let input_txt = workspace.path().join("input.txt");
    fs::write(&input_txt, "1\n2\n3\n4\n5\n").unwrap();
    let stream_out = Command::new(&stream_actor_exe)
        .args(["--feed.path", input_txt.to_str().unwrap()])
        .output()
        .expect("run stream-batch actor");
    assert!(
        stream_out.status.success(),
        "stream-batch failed: {}",
        String::from_utf8_lossy(&stream_out.stderr)
    );
    let lines: Vec<Value> = String::from_utf8(stream_out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        lines,
        vec![
            serde_json::json!({"batch": [1, 2, 3]}),
            serde_json::json!({"batch": [4, 5]}),
        ]
    );

    // 4. Delete the global actor cache and verify the bundled cel-scalar-actor STILL runs via its adjacent `.actors/` directory!
    fs::remove_dir_all(&actor_cache).unwrap();
    assert_eq!(
        run_json(&cel_actor_exe, &[]),
        serde_json::json!({"doubled": 42})
    );

    // 5. Verify static mode remains completely intact.
    let hello_def = repo_root().join("examples/hello-workflow.json");
    let hello_static_exe = workspace.path().join("hello-static");
    let static_build = workspace.path().join("hello-static-build");
    compile_project_with_options(
        &CompileRequest {
            definition: &hello_def,
            output: &hello_static_exe,
            locked: false,
            build_dir: Some(&static_build),
            support: &support,
        },
        &RunnerOptions { telemetry: false },
    )
    .expect("compile hello-workflow in static mode");
    assert_eq!(
        run_json(&hello_static_exe, &[]),
        serde_json::json!({"answer": 42})
    );
}
