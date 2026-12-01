use super::{http, workbench::Workbench};
use diesel::{Connection, SqliteConnection, connection::SimpleConnection};
use mf_chat::{
    ChatDatabase, ChatError, ChatHost, ConversationBackend, ConversationInputs, ConversationResult,
    HostConfig, Invocation, WorkflowProfile,
};
use mf_web_protocol::{Action, Phase, Reply, Request, Snapshot, Speaker};
use std::{
    path::Path,
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};

struct FixedReply;

impl ConversationBackend for FixedReply {
    fn invoke(
        &self,
        _: &Invocation,
        _: ConversationInputs,
        _: &mut mf_runtime::ExecutionContext,
        _: Option<&mut dyn FnMut(mf_chat::PreviewDelta) -> Result<(), ChatError>>,
        _: Option<&mf_telemetry::observation::Observer>,
    ) -> Result<ConversationResult, ChatError> {
        Ok(ConversationResult::assistant("**Saved reply**"))
    }
}

fn open(path: &Path) -> Workbench {
    let profile = WorkflowProfile::with_backend("default", Arc::new(FixedReply)).unwrap();
    Workbench::new(
        ChatHost::open(path, HostConfig::new(profile)).unwrap(),
        "workbench".into(),
        "default".into(),
    )
}

fn snapshot(reply: Reply) -> Box<Snapshot> {
    let Reply::State(s) = reply else {
        panic!("expected state")
    };
    s
}

fn state(w: &mut Workbench, history: Option<u64>) -> Box<Snapshot> {
    snapshot(w.handle(Request::State { history }).unwrap())
}

fn apply(w: &mut Workbench, action: Action) -> Box<Snapshot> {
    let revision = state(w, None).revision;
    snapshot(w.handle(Request::Apply { revision, action }).unwrap())
}

fn settled(w: &mut Workbench) -> Box<Snapshot> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let s = state(w, None);
        if !s.phase.running() {
            return s;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn reply_commits_once_and_reopens_without_reexecution() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.sqlite");
    let mut w = open(&path);
    let ready = state(&mut w, None);
    assert!(ready.session.is_none());
    assert!(
        w.handle(Request::Apply {
            revision: ready.revision,
            action: Action::Send { text: "  ".into() }
        })
        .is_err()
    );
    let send = || Request::Apply {
        revision: ready.revision,
        action: Action::Send {
            text: "hello\nEly".into(),
        },
    };
    w.handle(send()).unwrap();
    assert!(w.handle(send()).is_err());
    let done = settled(&mut w);
    assert_eq!(done.phase, Phase::Succeeded, "{:?}", done.detail);
    let history = done.history.unwrap();
    assert_eq!(history.items.len(), 2);
    assert_eq!(history.items[0].text, "hello\nEly");
    assert_eq!(history.items[1].text, "**Saved reply**");
    assert!(state(&mut w, Some(done.history_version)).history.is_none());
    let id = done.session.unwrap().id;
    drop(w);
    let mut w = open(&path);
    let Reply::Sessions { items, next } = w.handle(Request::Sessions { after: None }).unwrap()
    else {
        panic!("expected session list")
    };
    assert_eq!(items[0].id, id);
    assert!(next.is_none());
    let reopened = apply(&mut w, Action::Switch { id });
    assert_eq!(reopened.history.unwrap().items.len(), 2);
    assert_eq!(reopened.turn, done.turn);
    assert_eq!(reopened.phase, Phase::Succeeded);
    assert!(apply(&mut w, Action::New).session.is_none());
}

struct Call {
    prompt: String,
    finish: Sender<ConversationResult>,
}
struct Gated(Sender<Call>);
impl ConversationBackend for Gated {
    fn supports_steering(&self) -> bool {
        true
    }

    fn invoke_with_callbacks(
        &self,
        invocation: &Invocation,
        request: ConversationInputs,
        context: &mut mf_runtime::ExecutionContext,
        preview: Option<&mut dyn FnMut(mf_chat::PreviewDelta) -> Result<(), ChatError>>,
        observer: Option<&mf_telemetry::observation::Observer>,
        _: mf_runtime::callback::HostCallbacks,
    ) -> Result<ConversationResult, ChatError> {
        self.invoke(invocation, request, context, preview, observer)
    }

    fn invoke(
        &self,
        _: &Invocation,
        request: ConversationInputs,
        context: &mut mf_runtime::ExecutionContext,
        preview: Option<&mut dyn FnMut(mf_chat::PreviewDelta) -> Result<(), ChatError>>,
        _: Option<&mf_telemetry::observation::Observer>,
    ) -> Result<ConversationResult, ChatError> {
        if let Some(preview) = preview {
            preview(
                mf_chat::TextDelta {
                    model_call_id: "preview".into(),
                    text: format!("**{}**", request.prompt()?),
                }
                .into(),
            )?;
            preview(mf_chat::PreviewDelta::ToolCall {
                delta: mf_chat::ToolCallDelta {
                    model_call_id: "preview".into(),
                    index: 0,
                    arguments: "{\"expression\":".into(),
                    id: Some("call".into()),
                    name: Some("calculator".into()),
                },
            })?;
            preview(mf_chat::PreviewDelta::ToolOutput {
                delta: mf_chat::ToolOutputUpdate {
                    context: mf_chat::ToolOutputContext {
                        model_call_id: "preview".into(),
                        tool_call_id: "call".into(),
                        name: "calculator".into(),
                    },
                    value: "5".into(),
                },
            })?;
        }
        let (tx, rx) = mpsc::channel();
        self.0
            .send(Call {
                prompt: request.prompt()?.into(),
                finish: tx,
            })
            .unwrap();
        let result = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        if let Some(failure) = context.cancellation().failure() {
            return Err(failure.into());
        }
        Ok(result)
    }
}

fn gated(path: &Path) -> (Workbench, Receiver<Call>) {
    let (tx, calls) = mpsc::channel();
    let profile = WorkflowProfile::with_backend("default", Arc::new(Gated(tx))).unwrap();
    let mut config = HostConfig::new(profile);
    config.automatic_titles = false;
    (
        Workbench::new(
            ChatHost::open(path, config).unwrap(),
            "gated".into(),
            "default".into(),
        ),
        calls,
    )
}

fn call(calls: &Receiver<Call>, expected: &str) -> Sender<ConversationResult> {
    let call = calls.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(call.prompt, expected);
    call.finish
}

fn live_preview(w: &mut Workbench, prompt: &str) -> Box<Snapshot> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let expected = format!("**{prompt}**");
    loop {
        let s = state(w, None);
        assert_eq!(s.phase, Phase::Running);
        if s.submission.as_deref() == Some(prompt) && s.preview == [expected.as_str()] {
            return s;
        }
        assert!(Instant::now() < deadline, "no preview for {prompt}: {s:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn queues_are_independent_and_only_commit_releases_a_followup() {
    let dir = tempfile::tempdir().unwrap();
    let (mut w, calls) = gated(&dir.path().join("chat.sqlite"));
    let first = apply(&mut w, Action::Send { text: "one".into() });
    let finish = call(&calls, "one");
    assert!(first.can_steer);
    assert!(
        live_preview(&mut w, "one")
            .history
            .unwrap()
            .items
            .is_empty()
    );
    apply(&mut w, Action::Queue { text: "two".into() });
    apply(
        &mut w,
        Action::Queue {
            text: "three".into(),
        },
    );
    apply(
        &mut w,
        Action::Steer {
            text: "change course".into(),
        },
    );
    for (steering, expected) in [(true, "change course"), (false, "three")] {
        let s = apply(&mut w, Action::Withdraw { steering });
        let r = s.returned.unwrap();
        assert_eq!(r.text, expected);
        apply(&mut w, Action::AcceptReturned { id: r.id });
    }
    assert_eq!(state(&mut w, None).followups, ["two"]);
    assert!(calls.try_recv().is_err());
    finish
        .send(ConversationResult::assistant("one saved"))
        .unwrap();
    let finish = call(&calls, "two");
    let next = live_preview(&mut w, "two");
    assert_ne!(next.turn, first.turn);
    let items = next.history.unwrap().items;
    assert_eq!(items.len(), 2);
    assert_eq!(items[1].text, "one saved");
    finish
        .send(ConversationResult::assistant("two saved"))
        .unwrap();
    let s = settled(&mut w);
    assert_eq!(s.phase, Phase::Succeeded);
    let history = s.history.unwrap();
    assert_eq!(history.items.len(), 4);
    assert!(matches!(history.items[2].speaker, Speaker::Queued));
    assert_eq!(history.items[3].text, "two saved");
    assert!(s.preview.is_empty());
}

#[test]
fn stopped_turn_returns_input_and_retry_runs_a_new_turn() {
    for cancel in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (mut w, calls) = gated(&dir.path().join("chat.sqlite"));
        let first = apply(
            &mut w,
            Action::Send {
                text: "question".into(),
            },
        );
        let finish = call(&calls, "question");
        apply(
            &mut w,
            Action::Queue {
                text: "later".into(),
            },
        );
        if cancel {
            assert_eq!(apply(&mut w, Action::Cancel).phase, Phase::Stopping);
        }
        let mut result = ConversationResult::append(vec![]);
        result.status = "failed".into();
        result.error = Some("busy".into());
        finish.send(result).unwrap();
        let stopped = settled(&mut w);
        assert_eq!(
            stopped.phase,
            if cancel {
                Phase::Cancelled
            } else {
                Phase::Failed
            }
        );
        if cancel {
            assert_eq!(stopped.preview, ["**question**"]);
        } else {
            assert!(stopped.preview.is_empty());
        }
        let returned = stopped.returned.unwrap();
        assert_eq!(returned.text, "later");
        apply(&mut w, Action::AcceptReturned { id: returned.id });
        let revision = state(&mut w, None).revision;
        assert!(
            w.handle(Request::Apply {
                revision,
                action: Action::Save
            })
            .is_err()
        );
        let retry = apply(&mut w, Action::Retry);
        assert_ne!(retry.turn, first.turn);
        let finish = call(&calls, "question");
        assert_eq!(live_preview(&mut w, "question").turn, retry.turn);
        finish.send(ConversationResult::assistant("done")).unwrap();
        assert_eq!(settled(&mut w).phase, Phase::Succeeded);
        assert!(calls.try_recv().is_err());
    }
}

#[test]
fn unsaved_result_is_retained_and_storage_retry_never_releases_the_queue() {
    for discard in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.sqlite");
        let (mut w, calls) = gated(&path);
        let mut db = SqliteConnection::establish(path.to_str().unwrap()).unwrap();
        db.batch_execute("CREATE TRIGGER reject_result BEFORE UPDATE OF terminal_result ON model_calls BEGIN SELECT RAISE(ABORT, 'test write failure'); END;").unwrap();
        let first = apply(
            &mut w,
            Action::Send {
                text: "question".into(),
            },
        );
        let finish = call(&calls, "question");
        apply(
            &mut w,
            Action::Queue {
                text: "later".into(),
            },
        );
        finish
            .send(ConversationResult::assistant("complete reply"))
            .unwrap();
        let pending = settled(&mut w);
        assert_eq!(pending.phase, Phase::Unsaved);
        assert_eq!(pending.preview, ["complete reply"]);
        let r = pending.returned.unwrap();
        assert_eq!(r.text, "later");
        let ack = apply(&mut w, Action::AcceptReturned { id: r.id });
        assert!(
            w.handle(Request::Apply {
                revision: ack.revision,
                action: Action::New
            })
            .is_err()
        );
        assert!(
            w.handle(Request::Apply {
                revision: ack.revision,
                action: Action::Save
            })
            .is_err()
        );
        assert_eq!(state(&mut w, None).phase, Phase::Unsaved);
        db.batch_execute("DROP TRIGGER reject_result").unwrap();
        let end = apply(
            &mut w,
            if discard {
                Action::Discard
            } else {
                Action::Save
            },
        );
        assert_eq!(
            end.phase,
            if discard {
                Phase::Cancelled
            } else {
                Phase::Succeeded
            }
        );
        assert_eq!(end.turn, first.turn);
        assert_eq!(
            end.history.unwrap().items.len(),
            if discard { 1 } else { 2 }
        );
        assert!(calls.try_recv().is_err());
    }
}

fn assert_browser_headers(response: &reqwest::Response) {
    let headers = response.headers();
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    let csp = headers["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("script-src 'self' 'wasm-unsafe-eval'"));
    assert!(csp.contains("frame-ancestors 'none'"));
}

async fn assert_http_error(request: reqwest::RequestBuilder, expected: reqwest::StatusCode) {
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), expected, "{}", response.url());
    assert_browser_headers(&response);
    assert_eq!(response.headers()["content-type"], "application/json");
    assert!(
        matches!(response.json::<Reply>().await.unwrap(), Reply::Error { message } if !message.is_empty())
    );
}

#[tokio::test]
async fn loopback_listener_serves_only_allowed_assets_and_same_origin_json() {
    use reqwest::StatusCode;
    let dir = tempfile::tempdir().unwrap();
    let w = open(&dir.path().join("chat.sqlite"));
    std::fs::write(dir.path().join("index.html"), "chat").unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let serving = tokio::spawn(http::serve(listener, dir.path().canonicalize().unwrap(), w));
    let client = reqwest::Client::new();
    let home = client.get(&origin).send().await.unwrap();
    assert_browser_headers(&home);
    assert_eq!(home.headers()["content-type"], "text/html; charset=utf-8");
    assert_eq!(home.text().await.unwrap(), "chat");
    let api = format!("{origin}/api/chat");
    let post = || client.post(&api).json(&Request::State { history: None });
    assert_http_error(post(), StatusCode::FORBIDDEN).await;
    assert_http_error(
        post().header("Origin", "http://localhost"),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_http_error(
        post().header("Host", "localhost").header("Origin", &origin),
        StatusCode::FORBIDDEN,
    )
    .await;
    for path in ["/", "/absent"] {
        assert_http_error(
            client
                .get(format!("{origin}{path}"))
                .header("Host", "localhost"),
            StatusCode::FORBIDDEN,
        )
        .await;
    }
    assert_http_error(client.post(&api), StatusCode::FORBIDDEN).await;
    assert_http_error(
        client.post(&api).header("Origin", &origin),
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
    )
    .await;
    assert_http_error(
        client
            .post(&api)
            .header("Origin", &origin)
            .header("Content-Type", "application/problem+json")
            .body(r#"{"kind":"state"}"#),
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
    )
    .await;
    assert_http_error(client.get(&api), StatusCode::METHOD_NOT_ALLOWED).await;
    let head = client.head(&origin).send().await.unwrap();
    assert_eq!(head.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(head.headers()["allow"], "GET");
    assert_browser_headers(&head);

    let reply = post().header("Origin", &origin).send().await.unwrap();
    assert_browser_headers(&reply);
    assert_eq!(snapshot(reply.json().await.unwrap()).phase, Phase::Ready);
    for p in ["chat.sqlite", "Cargo.toml", "chat.js"] {
        assert_http_error(client.get(format!("{origin}/{p}")), StatusCode::NOT_FOUND).await;
    }
    serving.abort();
}

#[test]
fn only_packaged_web_assets_are_servable() {
    for p in [
        "/chat.sqlite",
        "/snippets/../../private.js",
        "/snippets/%2e%2e/a.js",
        "/snippets/a\\b.js",
        "/Cargo.toml",
    ] {
        assert!(http::asset(p).is_none());
    }
    for p in ["/", "/boot.js", "/chat_bg.wasm", "/snippets/mod/worker.js"] {
        assert!(http::asset(p).is_some());
    }
}

#[test]
fn display_clipping_preserves_utf8_boundaries() {
    let ascii = super::history::clipped("a".repeat(16 * 1024 + 1));
    assert!(ascii.ends_with("\n[display truncated]"));
    assert_eq!(ascii.len(), 16 * 1024 + "\n[display truncated]".len());
    let wide = super::history::clipped("é".repeat(9_000));
    assert!(wide.ends_with("\n[display truncated]"));
    assert!(wide.starts_with('é'));
}

#[test]
fn phases_describe_themselves() {
    for (phase, label) in [
        (Phase::Ready, "Ready"),
        (Phase::Running, "Running"),
        (Phase::Stopping, "Cancelling"),
        (Phase::Succeeded, "Saved"),
        (Phase::Failed, "Failed"),
        (Phase::Cancelled, "Cancelled"),
        (Phase::Unsaved, "Reply not saved"),
    ] {
        assert_eq!(phase.label(), label);
    }
    assert!(Phase::Running.running() && Phase::Stopping.running());
    assert!(!Phase::Ready.running() && !Phase::Unsaved.running());
}

#[test]
fn actions_are_rejected_outside_their_phase() {
    let dir = tempfile::tempdir().unwrap();
    let mut w = open(&dir.path().join("chat.sqlite"));
    let revision = state(&mut w, None).revision;
    let rejected = [
        Action::Queue { text: "q".into() },
        Action::Steer { text: "s".into() },
        Action::Withdraw { steering: false },
        Action::Withdraw { steering: true },
        Action::Cancel,
        Action::Retry,
        Action::Save,
        Action::Discard,
        Action::AcceptReturned { id: 7 },
        Action::Send { text: "  ".into() },
        Action::Send {
            text: "x".repeat(mf_web_protocol::MAX_INPUT_BYTES + 1),
        },
    ];
    for action in rejected {
        assert!(w.handle(Request::Apply { revision, action }).is_err());
    }
    assert_eq!(state(&mut w, None).revision, revision);
}

#[test]
fn sessions_are_scoped_to_the_profile() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.sqlite");
    let foreign = ChatDatabase::open(&path)
        .unwrap()
        .create_provisional_session("other", None, "foreign".into())
        .unwrap();
    let mut w = open(&path);
    let sent = apply(
        &mut w,
        Action::Send {
            text: "  Hello\nWorld".into(),
        },
    );
    assert_eq!(sent.session.as_ref().unwrap().title, "Hello");
    let done = settled(&mut w);
    let id = done.session.unwrap().id;
    assert!(done.elapsed_ms.is_some());
    let Reply::Sessions { items, next } = w.handle(Request::Sessions { after: None }).unwrap()
    else {
        panic!("expected session list")
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, id);
    assert_ne!(items[0].id, foreign.id);
    assert!(next.is_none());
    drop(w);
    let mut w = open(&path);
    let switched = apply(&mut w, Action::Switch { id });
    assert_eq!(switched.phase, Phase::Succeeded);
    assert_eq!(switched.turn, done.turn);
    assert!(switched.elapsed_ms.is_some());
}

#[test]
fn switch_rejects_unknown_archived_and_foreign_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.sqlite");
    let database = ChatDatabase::open(&path).unwrap();
    let foreign = database
        .create_provisional_session("other", None, "foreign".into())
        .unwrap();
    let archived = database
        .create_provisional_session("default", None, "archived".into())
        .unwrap();
    database.archive_session(&archived.id).unwrap();
    drop(database);
    let mut w = open(&path);
    for id in [foreign.id, archived.id, "missing".into()] {
        let revision = state(&mut w, None).revision;
        assert!(
            w.handle(Request::Apply {
                revision,
                action: Action::Switch { id }
            })
            .is_err()
        );
    }
    assert!(state(&mut w, None).session.is_none());
}

#[test]
fn web_chat_requires_the_packaged_assets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("assets");
    let load = || super::WebChat::from_assets(path.clone());
    assert!(
        load()
            .err()
            .unwrap()
            .to_string()
            .contains("open web assets")
    );
    std::fs::create_dir(&path).unwrap();
    for name in ["index.html", "boot.js", "chat.js", "chat_bg.wasm"] {
        assert!(load().err().unwrap().to_string().contains(name));
        std::fs::write(path.join(name), "packaged").unwrap();
    }
    assert_eq!(load().unwrap().assets, path.canonicalize().unwrap());
}

#[tokio::test]
async fn loopback_rejects_malformed_and_oversized_requests_and_serves_packaged_snippets() {
    use reqwest::StatusCode;
    let dir = tempfile::tempdir().unwrap();
    let w = open(&dir.path().join("chat.sqlite"));
    let assets = dir.path().join("assets");
    std::fs::create_dir_all(assets.join("snippets/mod")).unwrap();
    std::fs::write(assets.join("snippets/mod/worker.js"), "worker").unwrap();
    std::fs::write(dir.path().join("secret.js"), "secret").unwrap();
    std::os::unix::fs::symlink(
        dir.path().join("secret.js"),
        assets.join("snippets/leak.js"),
    )
    .unwrap();
    std::fs::create_dir(assets.join("chat.js")).unwrap();
    let assets = assets.canonicalize().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let serving = tokio::spawn(http::serve(listener, assets, w));
    let client = reqwest::Client::new();
    let api = format!("{origin}/api/chat");
    let post = |body: Vec<u8>| {
        client
            .post(&api)
            .header("Origin", &origin)
            .header("Content-Type", "application/json; charset=utf-8")
            .body(body)
    };
    for invalid in ["{", r#"{"kind":"unknown"}"#] {
        assert_http_error(post(invalid.into()), StatusCode::BAD_REQUEST).await;
    }
    let mut body = br#"{"kind":"state"}"#.to_vec();
    body.resize(2 * 1024 * 1024, b' ');
    let reply = post(body.clone())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let revision = snapshot(reply).revision;
    body.push(b' ');
    assert_http_error(post(body), StatusCode::PAYLOAD_TOO_LARGE).await;
    let apply = |revision, action| {
        client
            .post(&api)
            .header("Origin", &origin)
            .json(&Request::Apply { revision, action })
    };
    assert_http_error(apply(revision + 1, Action::New), StatusCode::CONFLICT).await;
    assert_http_error(
        apply(revision, Action::Send { text: " ".into() }),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_http_error(client.post(&origin), StatusCode::METHOD_NOT_ALLOWED).await;
    let snippet = client
        .get(format!("{origin}/snippets/mod/worker.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(snippet.status(), StatusCode::OK);
    assert_eq!(snippet.headers()["content-type"], "text/javascript");
    assert_eq!(snippet.text().await.unwrap(), "worker");
    for path in ["snippets/leak.js", "snippets/mod/absent.js", "chat.js"] {
        assert_eq!(
            client
                .get(format!("{origin}/{path}"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    serving.abort();
}

#[test]
fn history_maps_system_and_tool_rows_with_model_calls() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.sqlite");
    let preset = ChatDatabase::open(&path)
        .unwrap()
        .create_provisional_session("default", Some("instructions".into()), "preset".into())
        .unwrap();
    let (tx, calls) = mpsc::channel();
    let mut config =
        HostConfig::new(WorkflowProfile::with_backend("default", Arc::new(Gated(tx))).unwrap());
    config.automatic_titles = false;
    let mut w = Workbench::new(
        ChatHost::open(&path, config).unwrap(),
        "gated".into(),
        "default".into(),
    );
    apply(&mut w, Action::Switch { id: preset.id });
    apply(
        &mut w,
        Action::Send {
            text: "question".into(),
        },
    );
    let finish = call(&calls, "question");
    let messages: Vec<mf_chat::ChatMessage> = serde_json::from_value(serde_json::json!([
        {"role": "assistant", "content": "calling", "tool_calls": [
            {"id": "call", "name": "calculator", "arguments": {"expression": "2+3"}}
        ]},
        {"role": "tool", "tool_call_id": "call", "content": "5"},
        {"role": "assistant", "content": "Five."}
    ]))
    .unwrap();
    let mut result = mf_chat::ConversationResult::append(messages);
    result.usages = serde_json::from_value(serde_json::json!([{
        "call_id": "model",
        "model": "fixture",
        "usage": {"total_tokens": 12},
        "attribution": {"purpose": "conversation"}
    }]))
    .unwrap();
    finish.send(result).unwrap();
    let done = settled(&mut w);
    assert_eq!(done.phase, Phase::Succeeded, "{:?}", done.detail);
    let history = done.history.unwrap();
    let speakers: Vec<String> = history
        .items
        .iter()
        .map(|row| format!("{:?}", row.speaker))
        .collect();
    assert_eq!(speakers.first().map(String::as_str), Some("User"));
    assert!(
        speakers.iter().any(|s| s.starts_with("Tool")),
        "{speakers:?}"
    );
    let tool = history
        .items
        .iter()
        .find(|row| matches!(row.speaker, Speaker::Assistant) && !row.calls.is_empty())
        .expect("assistant tool call");
    assert_eq!(tool.calls[0].name, "calculator");
    assert!(tool.calls[0].arguments.contains("2+3"));
    assert_eq!(history.calls.len(), 1);
    assert_eq!(history.calls[0].model, "fixture");
    assert_eq!(history.calls[0].total_tokens, Some(12));
    assert_eq!(history.calls[0].purpose.as_deref(), Some("conversation"));
    assert_eq!(history.calls[0].turn, done.turn.unwrap());
}

#[test]
fn pending_returned_input_blocks_other_actions_and_previews_describe_tools() {
    let dir = tempfile::tempdir().unwrap();
    let (mut w, calls) = gated(&dir.path().join("chat.sqlite"));
    apply(&mut w, Action::Send { text: "one".into() });
    let finish = call(&calls, "one");
    let running = state(&mut w, None);
    assert_eq!(running.phase, Phase::Running);
    for steering in [false, true] {
        assert!(
            w.handle(Request::Apply {
                revision: running.revision,
                action: Action::Withdraw { steering }
            })
            .is_err(),
            "withdraw {steering}"
        );
    }
    apply(
        &mut w,
        Action::Queue {
            text: "later".into(),
        },
    );
    apply(&mut w, Action::Cancel);
    finish
        .send(mf_chat::ConversationResult::assistant("stopped"))
        .unwrap();
    let stopped = settled(&mut w);
    let returned = stopped.returned.unwrap();
    assert_eq!(returned.text, "later");
    let revision = state(&mut w, None).revision;
    for action in [
        Action::Send {
            text: "blocked".into(),
        },
        Action::New,
        Action::Retry,
    ] {
        assert!(w.handle(Request::Apply { revision, action }).is_err());
    }
    apply(&mut w, Action::AcceptReturned { id: returned.id });
    apply(&mut w, Action::New);
}

#[test]
fn switching_restores_failed_and_cancelled_turn_states() {
    for cancel in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.sqlite");
        let (mut w, calls) = gated(&path);
        apply(
            &mut w,
            Action::Send {
                text: "question".into(),
            },
        );
        let finish = call(&calls, "question");
        if cancel {
            apply(&mut w, Action::Cancel);
        }
        let mut result = mf_chat::ConversationResult::append(vec![]);
        result.status = "failed".into();
        result.error = Some("provider unavailable".into());
        finish.send(result).unwrap();
        let stopped = settled(&mut w);
        let id = stopped.session.unwrap().id;
        let expected = if cancel {
            Phase::Cancelled
        } else {
            Phase::Failed
        };
        assert_eq!(stopped.phase, expected);
        drop(w);
        let mut w = gated(&path).0;
        let switched = apply(&mut w, Action::Switch { id });
        assert_eq!(switched.phase, expected);
        assert!(switched.detail.is_some());
    }
}
