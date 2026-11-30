use super::{http, workbench::Workbench};
use diesel::{Connection, SqliteConnection, connection::SimpleConnection};
use mf_chat::{
    ChatError, ChatHost, ConversationBackend, ConversationInputs, ConversationResult, HostConfig,
    Invocation, WorkflowProfile,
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

fn open(path: &Path) -> Workbench {
    let flow = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/chat-echo-flow.json");
    let profile = WorkflowProfile::from_path("default", &flow, Default::default()).unwrap();
    Workbench::new(
        ChatHost::open(path, HostConfig::new(profile)).unwrap(),
        "echo".into(),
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
fn echo_commits_once_and_reopens_without_reexecution() {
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
    assert_eq!(history.items[1].text, "Echo: hello\nEly");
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
                    text: "partial".into(),
                }
                .into(),
            )?;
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

#[test]
fn queues_are_independent_and_only_commit_releases_a_followup() {
    let dir = tempfile::tempdir().unwrap();
    let (mut w, calls) = gated(&dir.path().join("chat.sqlite"));
    let first = apply(&mut w, Action::Send { text: "one".into() });
    let finish = call(&calls, "one");
    assert!(first.can_steer);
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
    call(&calls, "two")
        .send(ConversationResult::assistant("two saved"))
        .unwrap();
    let s = settled(&mut w);
    assert_eq!(s.phase, Phase::Succeeded);
    let history = s.history.unwrap();
    assert_eq!(history.items.len(), 4);
    assert!(matches!(history.items[2].speaker, Speaker::Queued));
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
        if !cancel {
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
        call(&calls, "question")
            .send(ConversationResult::assistant("done"))
            .unwrap();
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
        assert_eq!(pending.preview, "complete reply");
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
    assert_eq!(home.text().await.unwrap(), "chat");
    let api = format!("{origin}/api/chat");
    let post = || client.post(&api).json(&Request::State { history: None });
    assert_eq!(post().send().await.unwrap().status(), StatusCode::FORBIDDEN);
    assert_eq!(
        post()
            .header("Origin", "http://localhost")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post()
            .header("Host", "localhost")
            .header("Origin", &origin)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .post(&api)
            .header("Origin", &origin)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    assert_eq!(
        client.get(&api).send().await.unwrap().status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    let reply = post()
        .header("Origin", &origin)
        .send()
        .await
        .unwrap()
        .json::<Reply>()
        .await
        .unwrap();
    assert_eq!(snapshot(reply).phase, Phase::Ready);
    for p in ["chat.sqlite", "Cargo.toml", "chat.js"] {
        assert_eq!(
            client
                .get(format!("{origin}/{p}"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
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
