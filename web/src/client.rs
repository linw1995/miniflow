use ely_gpui_component::forms::{InputEvent, TextInput};
use gloo_net::http::Request as Http;
use gloo_timers::future::TimeoutFuture;
use gpui::{
    AppContext, Context, Entity, FocusHandle, Focusable, ScrollHandle, Subscription, Window,
};
use mf_web_protocol::{Action, History, Phase, Reply, Request, Session, Snapshot};
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq)]
pub enum Picker {
    Commands,
    Sessions,
}

pub struct Workbench {
    pub field: Entity<TextInput>,
    pub scope: FocusHandle,
    pub root: FocusHandle,
    pub scroll: ScrollHandle,
    pub state: Option<Box<Snapshot>>,
    pub history: History,
    pub error: Option<String>,
    pub busy: bool,
    pub inspect: bool,
    pub picker: Option<Picker>,
    pub sessions: Vec<Session>,
    pub next: Option<String>,
    history_version: Option<u64>,
    generation: u64,
    polling: bool,
    restored: Option<u64>,
    drafts: HashMap<Option<String>, String>,
    _changes: Subscription,
}

async fn exchange(request: &Request) -> Result<Reply, gloo_net::Error> {
    Http::post("/api/chat")
        .json(request)?
        .send()
        .await?
        .json()
        .await
}

impl Workbench {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let field = cx.new(|cx| {
            TextInput::new(window, cx)
                .multi_line(1, 8)
                .label("Message")
                .placeholder("Message this workflow...")
        });
        window.focus(&field.read(cx).focus_handle(cx), cx);
        let changes = cx.subscribe(&field, |_, _, _: &InputEvent, cx| cx.notify());
        cx.spawn(async move |this, cx| {
            loop {
                let Ok(delay) = this.update(cx, |view, cx| {
                    if !view.busy && !view.polling {
                        view.request(
                            Request::State {
                                history: view.history_version,
                            },
                            None,
                            cx,
                        );
                    }
                    if view.phase().running() { 180 } else { 1200 }
                }) else {
                    break;
                };
                TimeoutFuture::new(delay).await;
            }
        })
        .detach();
        Self {
            field,
            scope: cx.focus_handle(),
            root: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            state: None,
            history: History::default(),
            error: None,
            busy: false,
            inspect: false,
            picker: None,
            sessions: vec![],
            next: None,
            history_version: None,
            generation: 0,
            polling: false,
            restored: None,
            drafts: HashMap::new(),
            _changes: changes,
        }
    }

    pub fn phase(&self) -> Phase {
        self.state.as_ref().map_or(Phase::Ready, |s| s.phase)
    }

    fn session(&self) -> Option<String> {
        self.state
            .as_ref()
            .and_then(|s| s.session.as_ref())
            .map(|s| s.id.clone())
    }

    fn request(&mut self, request: Request, clear: Option<String>, cx: &mut Context<Self>) {
        let poll = matches!(request, Request::State { .. });
        if !poll && self.busy {
            return;
        }
        self.generation += 1;
        let generation = self.generation;
        self.polling = poll;
        self.busy = !poll;
        if !poll {
            self.error = None;
            cx.notify();
        }
        cx.spawn(async move |this, cx| {
            let reply = exchange(&request).await;
            let _ = this.update(cx, |view, cx| {
                // A slow poll must never replace a later command's state or clear its draft.
                if view.generation != generation {
                    return;
                }
                view.polling = false;
                view.busy = false;
                match reply {
                    Ok(Reply::State(mut state)) => {
                        if clear
                            .as_ref()
                            .is_some_and(|sent| view.field.read(cx).text() == sent)
                        {
                            view.field.update(cx, |field, cx| field.set_text("", cx));
                        }
                        let previous = view.session();
                        let session = state.session.as_ref().map(|s| s.id.clone());
                        let switching = matches!(
                            request,
                            Request::Apply {
                                action: Action::New | Action::Switch { .. },
                                ..
                            }
                        );
                        if previous != session && (switching || previous.is_some()) {
                            view.drafts
                                .insert(previous, view.field.read(cx).text().to_owned());
                            let text = view.drafts.remove(&session).unwrap_or_default();
                            view.field.update(cx, |field, cx| field.set_text(text, cx));
                        }
                        if let Some(history) = state.history.take() {
                            view.history = history;
                            view.history_version = Some(state.history_version);
                            view.scroll.scroll_to_bottom();
                        }
                        if let Some(r) = &state.returned
                            && view.restored != Some(r.id)
                        {
                            let draft = view.field.read(cx).text();
                            let joined = if draft.is_empty() {
                                r.text.clone()
                            } else {
                                format!("{draft}\n\n{}", r.text)
                            };
                            view.field
                                .update(cx, |field, cx| field.set_text(joined, cx));
                            view.restored = Some(r.id);
                        }
                        let returned = state.returned.as_ref().map(|r| r.id);
                        view.state = Some(state);
                        if let Some(id) = returned {
                            view.apply(Action::AcceptReturned { id }, cx);
                        }
                    }
                    Ok(Reply::Sessions { items, next }) => {
                        view.sessions.extend(items);
                        view.next = next;
                    }
                    Ok(Reply::Error { message }) => {
                        view.error = Some(message);
                    }
                    Err(error) => {
                        view.error = Some(error.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn apply(&mut self, action: Action, cx: &mut Context<Self>) {
        let Some(state) = &self.state else { return };
        let clear = match &action {
            Action::Send { text } | Action::Queue { text } | Action::Steer { text } => {
                Some(text.clone())
            }
            _ => None,
        };
        self.request(
            Request::Apply {
                revision: state.revision,
                action,
            },
            clear,
            cx,
        );
    }

    pub fn send(&mut self, steer: bool, cx: &mut Context<Self>) {
        let text = self.field.read(cx).text().to_owned();
        if text.trim().is_empty() {
            return;
        }
        let action = if steer {
            if !self.state.as_ref().is_some_and(|s| s.can_steer) {
                return;
            }
            Action::Steer { text }
        } else if self.phase() == Phase::Running {
            Action::Queue { text }
        } else if matches!(self.phase(), Phase::Unsaved | Phase::Stopping) {
            return;
        } else {
            Action::Send { text }
        };
        self.apply(action, cx);
    }

    pub fn show_picker(&mut self, which: Picker, cx: &mut Context<Self>) {
        if self.busy
            || which == Picker::Sessions
                && (self.phase().running() || self.phase() == Phase::Unsaved)
        {
            return;
        }
        self.picker = Some(which);
        if which == Picker::Sessions {
            self.sessions.clear();
            self.next = None;
            self.request(Request::Sessions { after: None }, None, cx);
        }
        cx.notify();
    }

    pub fn command(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.picker = None;
        match key {
            "commands" => self.show_picker(Picker::Commands, cx),
            "sessions" => self.show_picker(Picker::Sessions, cx),
            "next-page" => {
                self.picker = Some(Picker::Sessions);
                self.request(
                    Request::Sessions {
                        after: self.next.clone(),
                    },
                    None,
                    cx,
                );
            }
            "inspect" => self.inspect = !self.inspect,
            "new" => self.apply(Action::New, cx),
            "cancel" => self.apply(Action::Cancel, cx),
            "retry" => self.apply(Action::Retry, cx),
            "save" => self.apply(Action::Save, cx),
            "discard" => self.apply(Action::Discard, cx),
            "withdraw" => self.apply(Action::Withdraw { steering: false }, cx),
            "unsteer" => self.apply(Action::Withdraw { steering: true }, cx),
            "steer" => self.send(true, cx),
            _ => {
                if let Some(id) = key.strip_prefix("session:") {
                    self.apply(Action::Switch { id: id.to_owned() }, cx);
                }
            }
        }
        if self.picker.is_none() {
            self.focus_editor(window, cx);
        }
        cx.notify();
    }

    pub fn focus_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.field.read(cx).focus_handle(cx), cx);
        cx.notify();
    }
}
