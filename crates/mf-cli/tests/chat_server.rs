#![cfg(unix)]

#[path = "support/examples.rs"]
#[allow(dead_code)]
mod example_support;

use mf_cli::server::{BindConfig, RunningServer, auth::AuthConfig, chat_hub::ChatHubConfig};
use mf_compiler::{CompileRequest, SupportPackages, compile_project};
use mf_protocol::{
    ErrorCode, GlobalEvent, ObservationTarget, ServerMode, WsServerMessage,
    chat::{CreateSessionRequest, SessionEvent, SessionPhase, SubmitTurnRequest},
};
use mf_tui::{
    chat::ChatOptions,
    remote::{HttpClient, RemoteEndpoint, RemoteError, RemoteEvent, WsClientHandle},
    run::RunOptions,
};
use mfn_llm::test_support::{Reply, Server as Provider};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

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
        support: &SupportPackages::Local {
            crates_dir: Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap()
                .into(),
        },
    })
    .unwrap();
    runner
}

#[test]
fn chat_server_supports_multi_client_shared_attach_disconnect_resilience_and_reload() {
    let root = tempfile::tempdir().unwrap();
    let runner = compile_chat_title(root.path());
    let provider = Provider::start(vec![
        Reply::stream_text("Hello from shared session"),
        Reply::stream_text("Second concurrent reply"),
        Reply::text("Title A"),
        Reply::text("Title B"),
    ]);

    let db_path = root.path().join("chat.sqlite");
    let config = ChatHubConfig::new(
        runner,
        ChatOptions {
            database_path: db_path.clone(),
            profile: "default".into(),
            run: RunOptions {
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
        },
    );
    let auth = AuthConfig::generate();
    let token = auth.token().unwrap().to_owned();
    let (server, _hub) =
        RunningServer::start_chat(config, BindConfig::ephemeral_loopback(), auth, None).unwrap();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let endpoint = RemoteEndpoint::parse(&server.endpoint_uri()).unwrap();

    // Unauthenticated client rejected with 401.
    let unauth = HttpClient::new(endpoint.clone(), None).unwrap();
    assert!(matches!(
        runtime.block_on(unauth.server_info()),
        Err(RemoteError::Api {
            code: ErrorCode::Unauthorized,
            ..
        })
    ));

    // Authenticated client handshakes and creates two sessions.
    let client_a = HttpClient::new(endpoint.clone(), Some(token.clone())).unwrap();
    let client_b = HttpClient::new(endpoint.clone(), Some(token.clone())).unwrap();
    let info = runtime.block_on(client_a.server_info()).unwrap();
    assert_eq!(info.mode, ServerMode::Chat);

    let session_1 = runtime
        .block_on(client_a.create_session(&CreateSessionRequest {
            title: Some("Manual Title 1".into()),
            ..Default::default()
        }))
        .unwrap();
    // Concurrently, Client B submits on session_2 (using a manual title so no title LLM call races).
    let session_2 = runtime
        .block_on(client_b.create_session(&CreateSessionRequest {
            title: Some("Manual Title 2".into()),
            ..Default::default()
        }))
        .unwrap();

    // Both clients attach to session_1; client_b also subscribes to execution observation.
    let ws_a = WsClientHandle::spawn(runtime.handle(), endpoint.clone(), Some(token.clone()));
    let ws_b = WsClientHandle::spawn(runtime.handle(), endpoint.clone(), Some(token.clone()));
    ws_a.subscribe_session(session_1.id.clone(), None);
    ws_b.subscribe_session(session_1.id.clone(), None);
    ws_b.subscribe_observation(
        ObservationTarget::Session {
            session_id: session_1.id.clone(),
        },
        true,
        None,
    );

    // Wait briefly for initial snapshots so both clients are subscribed before submission.
    let wait_snapshot = |ws: &WsClientHandle| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(RemoteEvent::Message(msg)) = ws.try_recv()
                && matches!(*msg, WsServerMessage::SessionSnapshot { .. })
            {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("did not receive initial SessionSnapshot");
    };
    wait_snapshot(&ws_a);
    wait_snapshot(&ws_b);

    // Client A submits on session_1, then immediately disconnects its WS.
    // The server MUST keep executing and deliver live events + observation to Client B.
    let _started = runtime
        .block_on(client_a.submit_turn(
            &session_1.id,
            &SubmitTurnRequest {
                prompt: "Say hello".into(),
                expected_revision: None,
                queue_if_busy: false,
                client_id: Some(ws_a.client_id().into()),
            },
        ))
        .unwrap();
    drop(ws_a);

    // Concurrently, Client B submits on session_2.
    let _started_2 = runtime
        .block_on(client_b.submit_turn(
            &session_2.id,
            &SubmitTurnRequest {
                prompt: "Run concurrently".into(),
                expected_revision: None,
                queue_if_busy: false,
                client_id: Some(ws_b.client_id().into()),
            },
        ))
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut saw_preview = false;
    let mut saw_finished = false;
    let mut saw_obs_started = false;
    while Instant::now() < deadline && !(saw_finished && saw_obs_started) {
        if let Some(ev) = ws_b.try_recv() {
            if let RemoteEvent::Message(msg) = ev {
                match *msg {
                    WsServerMessage::SessionEvent { envelope }
                        if envelope.session_id == session_1.id =>
                    {
                        match envelope.event {
                            SessionEvent::PreviewDelta { .. } => saw_preview = true,
                            SessionEvent::TurnFinished { phase, .. } => {
                                assert_eq!(phase, SessionPhase::Succeeded);
                                saw_finished = true;
                            }
                            _ => {}
                        }
                    }
                    WsServerMessage::ObservationStarted {
                        target: ObservationTarget::Session { session_id },
                        ..
                    } if session_id == session_1.id => {
                        saw_obs_started = true;
                    }
                    _ => {}
                }
            }
        } else {
            thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(
        saw_preview,
        "observer client should receive live preview deltas"
    );
    assert!(
        saw_finished,
        "turn must finish even after submitter WS disconnected"
    );
    assert!(
        saw_obs_started,
        "observer client should receive ObservationStarted"
    );

    // Verify persisted display page over HTTP.
    let page = runtime
        .block_on(client_a.display_page(&session_1.id, 0, 50))
        .unwrap();
    assert!(page.messages.len() >= 2);

    // Wait for concurrent session_2 to settle too.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let state = runtime
            .block_on(client_b.session_state(&session_2.id))
            .unwrap();
        if state.phase == SessionPhase::Succeeded {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "session_2 did not finish: {state:?}"
        );
        thread::sleep(Duration::from_millis(25));
    }

    // Trigger hot reload and verify GlobalEvent::WorkflowReloaded broadcast.
    let reloaded = runtime.block_on(client_a.reload()).unwrap();
    assert!(reloaded.server.is_some());
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_reload = false;
    while Instant::now() < deadline && !saw_reload {
        if let Some(RemoteEvent::Message(msg)) = ws_b.try_recv()
            && matches!(
                *msg,
                WsServerMessage::GlobalEvent {
                    event: GlobalEvent::WorkflowReloaded { .. }
                }
            )
        {
            saw_reload = true;
        } else {
            thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(saw_reload, "expected GlobalEvent::WorkflowReloaded");

    drop(ws_b);
    server.shutdown();
}

#[test]
fn chat_server_binds_unix_socket_with_0600_and_releases_db_on_shutdown() {
    let root = tempfile::tempdir().unwrap();
    let runner = compile_chat_title(root.path());
    let sock = root.path().join("chat.sock");
    let db_path = root.path().join("chat.sqlite");

    let config = ChatHubConfig::new(
        runner,
        ChatOptions {
            database_path: db_path.clone(),
            profile: "default".into(),
            run: RunOptions {
                arguments: vec![
                    "--params.model".into(),
                    "fixture-model".into(),
                    "--params.api_key".into(),
                    "synthetic-key".into(),
                ],
                ..Default::default()
            },
        },
    );
    let bind = BindConfig {
        tcp: None,
        unix: Some(sock.clone()),
    };
    let (server, hub) =
        RunningServer::start_chat(config, bind, AuthConfig::Disabled, None).unwrap();

    let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let endpoint = RemoteEndpoint::parse(&server.endpoint_uri()).unwrap();
    let client = HttpClient::new(endpoint, None).unwrap();
    let info = runtime.block_on(client.server_info()).unwrap();
    assert_eq!(info.mode, ServerMode::Chat);

    drop(hub);
    server.shutdown();
    assert!(!sock.exists());
    // Database lock must be released cleanly so another owner can open it.
    let _db = mf_chat::ChatDatabase::open(&db_path).unwrap();
}
