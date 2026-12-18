#![cfg(unix)]

#[path = "support/examples.rs"]
#[allow(dead_code)]
mod example_support;

use mf_compiler::{CompileRequest, SupportPackages, compile_project};
use mfn_llm::test_support::{Reply, Server as Provider};
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn installed_cli_serves_a_source_free_chat_and_releases_its_database_on_ctrl_c() {
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let cli = bin.join("mf");
    fs::copy(env!("CARGO_BIN_EXE_mf"), &cli).unwrap();
    let runner = root.path().join("chat-title");
    let sources = tempfile::tempdir().unwrap();
    let definition = example_support::stage_example(sources.path(), "chat-title-flow.json");
    compile_project(&CompileRequest {
        definition: &definition,
        output: &runner,
        build_dir: Some(&sources.path().join("build")),
        locked: false,
        support: &SupportPackages::Local {
            crates_dir: Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap()
                .into(),
        },
    })
    .unwrap();
    sources.close().unwrap();

    let provider = Provider::start(vec![
        Reply::stream_text("**A reply**"),
        Reply::text("Local chat"),
    ]);
    let cwd = tempfile::tempdir().unwrap();
    let database = cwd.path().join("chat.sqlite");
    let mut command = Command::new(cli);
    command
        .current_dir(cwd.path())
        .env("HOME", cwd.path())
        .arg("run")
        .arg(runner)
        .args(["--chat", "--web", "--chat-profile", "browser", "--chat-db"])
        .arg(&database)
        .args([
            "--params.base_url",
            &provider.base_url,
            "--params.model",
            "fixture-model",
            "--params.api_key",
            "fixture-only",
        ])
        .stdin(Stdio::null());
    let missing = command.output().unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("share/miniflow/chat-web"));
    assert!(!database.exists());

    let assets = root.path().join("share/miniflow/chat-web");
    fs::create_dir_all(&assets).unwrap();
    for name in ["index.html", "boot.js", "chat.js", "chat_bg.wasm"] {
        fs::write(assets.join(name), name).unwrap();
    }
    let mut server = Server(command.stdout(Stdio::piped()).spawn().unwrap());
    let stdout = server.0.stdout.take().unwrap();
    let (send, recv) = mpsc::channel();
    thread::spawn(move || send.send(BufReader::new(stdout).lines().next()).ok());
    let timeout = Duration::from_secs(15);
    let line = recv
        .recv_timeout(timeout)
        .unwrap()
        .expect("server URL")
        .unwrap();
    let origin = line
        .strip_prefix("Open ")
        .unwrap()
        .strip_suffix('/')
        .unwrap();
    assert!(origin.starts_with("http://127.0.0.1:"));
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(timeout)
        .build()
        .unwrap();
    assert_eq!(
        client
            .get(origin)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .unwrap(),
        "index.html"
    );
    let info: Value = client
        .get(format!("{origin}/api/v1/server"))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(info["mode"], "chat");
    assert_eq!(info["workflow_name"], "chat-title");
    assert_eq!(info["chat"]["profile"], "browser");

    // Loopback --web rejects cross-origin mutating requests and missing Origin headers.
    let cross_origin = client
        .post(format!("{origin}/api/v1/sessions"))
        .header("Origin", "http://evil.example")
        .json(&json!({}))
        .send()
        .unwrap();
    assert_eq!(cross_origin.status(), reqwest::StatusCode::FORBIDDEN);

    let session: Value = client
        .post(format!("{origin}/api/v1/sessions"))
        .header("Origin", origin)
        .json(&json!({"prompt_title": "hello"}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let session_id = session["id"].as_str().unwrap().to_owned();

    let mut snap: Value = client
        .post(format!("{origin}/api/v1/sessions/{session_id}/turns"))
        .header("Origin", origin)
        .json(&json!({"prompt": "hello"}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let deadline = Instant::now() + timeout;
    let mut phase = snap["snapshot"]["phase"]
        .as_str()
        .unwrap_or("running")
        .to_owned();
    while phase == "running" {
        assert!(Instant::now() < deadline, "{snap}");
        thread::sleep(Duration::from_millis(25));
        snap = client
            .get(format!("{origin}/api/v1/sessions/{session_id}/state"))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        phase = snap["phase"].as_str().unwrap_or("running").to_owned();
    }
    assert_eq!(phase, "succeeded", "{snap}");
    let page: Value = client
        .get(format!(
            "{origin}/api/v1/sessions/{session_id}/messages?start=0&end=50"
        ))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(
        page["messages"][1]["message"]["content"]["text"],
        "**A reply**"
    );

    kill(
        Pid::from_raw(server.0.id().try_into().unwrap()),
        Signal::SIGINT,
    )
    .unwrap();
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = server.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "server did not exit on SIGINT");
        thread::sleep(Duration::from_millis(25));
    };
    assert!(status.success(), "{status}");
    let saved = mf_chat::ChatDatabase::open(database)
        .unwrap()
        .session(&session_id)
        .unwrap();
    assert_eq!(saved.profile, "browser");
}
