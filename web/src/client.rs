use crate::history::Transcript;
use ely_gpui_component::forms::{InputEvent, TextInput};
use gloo_net::http::Request as Http;
use gloo_timers::future::TimeoutFuture;
use gpui::{
    AppContext, Context, Entity, FocusHandle, Focusable, FollowMode, ListAlignment, ListOffset,
    ListState, Subscription, Window, px,
};
use mf_web_protocol::{
    Action, HISTORY_BLOCK, History, HistoryBlock, Phase, Reply, Request, Session, Snapshot,
};
use std::{collections::BTreeSet, ops::Range, rc::Rc};

/// How many positions above the viewport to keep filled while the reader scrolls up.
const LOOKAHEAD: usize = 16;
/// Height hint for records that have not been measured yet; positioning anchors on indices.
const HINT_HEIGHT: f32 = 108.;

#[derive(Clone, Copy, PartialEq)]
pub enum Picker {
    Commands,
    Sessions,
}

pub struct Workbench {
    pub field: Entity<TextInput>,
    pub scope: FocusHandle,
    pub root: FocusHandle,
    pub state: Option<Box<Snapshot>>,
    pub transcript: Rc<Transcript>,
    pub entries: Rc<Vec<crate::history::Entry>>,
    structure: (u64, bool),
    pub list: ListState,
    /// The reader scrolled away from the newest records.
    pub away: bool,
    /// Records that arrived while the reader was away.
    pub fresh: usize,
    pub error: Option<String>,
    pub busy: bool,
    pub picker: Option<Picker>,
    pub sessions: Vec<Session>,
    pub next: Option<String>,
    history_version: Option<u64>,
    generation: u64,
    restored: Option<u64>,
    drafts: std::collections::HashMap<Option<String>, String>,
    loading: BTreeSet<i64>,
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

fn common_prefix(left: &[crate::history::Entry], right: &[crate::history::Entry]) -> usize {
    left.iter()
        .zip(right)
        .take_while(|(left, right)| left == right)
        .count()
}

/// Where the old top entry sits in the new list after earlier blocks filled its gap. A reader
/// who scrolled into the placeholder wants the records it stood for, so the first one that
/// paints anchors the list; a placeholder whose records all collapse into earlier cards leaves
/// the following record as the anchor, never the tail.
fn resolve(
    entries: &[crate::history::Entry],
    transcript: &Transcript,
    anchor: crate::history::Entry,
) -> Option<usize> {
    use crate::history::Entry;
    let paints = |sequence: &i64| {
        transcript
            .row(*sequence)
            .is_some_and(|row| transcript.renders(row))
    };
    match anchor {
        Entry::Gap(block) => entries.iter().position(|entry| match entry {
            Entry::Row(sequence) => *sequence >= block * HISTORY_BLOCK && paints(sequence),
            Entry::Gap(next) => *next > block,
            Entry::Live => false,
        }),
        anchor => entries
            .iter()
            .position(|entry| *entry == anchor)
            .or_else(|| {
                // A partial block can turn back into a placeholder while its records are reread.
                let Entry::Row(sequence) = anchor else {
                    return None;
                };
                entries
                    .iter()
                    .position(|entry| *entry == Entry::Gap(sequence.div_euclid(HISTORY_BLOCK)))
            }),
    }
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
        let list = ListState::new(0, ListAlignment::Bottom, px(400.));
        list.set_follow_mode(FollowMode::Tail);
        let mut view = Self {
            field,
            scope: cx.focus_handle(),
            root: cx.focus_handle(),
            state: None,
            transcript: Rc::default(),
            entries: Rc::default(),
            structure: (0, false),
            list: list.clone(),
            away: false,
            fresh: 0,
            error: None,
            busy: false,
            picker: None,
            sessions: vec![],
            next: None,
            history_version: None,
            generation: 0,
            restored: None,
            drafts: std::collections::HashMap::new(),
            loading: BTreeSet::new(),
            _changes: changes,
        };
        let weak = cx.entity().downgrade();
        list.set_scroll_handler(move |event, window, cx| {
            let away = event.is_scrolled;
            let weak = weak.clone();
            // Defer the load so the request never runs inside the list's own scroll handling.
            window.defer(cx, move |_, cx| {
                let _ = weak.update(cx, |view, cx| view.observe(away, cx));
            });
        });
        view.poll_state(cx);
        view
    }

    fn poll_state(&mut self, cx: &mut Context<Self>) {
        self.request(
            Request::State {
                history: self.history_version,
            },
            None,
            cx,
        );
    }

    fn schedule_poll(&self, cx: &mut Context<Self>) {
        let delay = if self.phase().running() { 100 } else { 1200 };
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            TimeoutFuture::new(delay).await;
            let _ = this.update(cx, |view, cx| {
                if view.generation == generation {
                    view.poll_state(cx);
                }
            });
        })
        .detach();
    }

    pub fn phase(&self) -> Phase {
        self.state.as_ref().map_or(Phase::Ready, |s| s.phase)
    }

    pub fn reading_past(&self) -> bool {
        self.away
    }

    fn session(&self) -> Option<String> {
        self.state
            .as_ref()
            .and_then(|s| s.session.as_ref())
            .map(|s| s.id.clone())
    }

    /// Jump to the newest records and keep following them.
    pub fn follow(&mut self, cx: &mut Context<Self>) {
        self.away = false;
        self.fresh = 0;
        self.list.set_follow_mode(FollowMode::Tail);
        cx.notify();
    }

    fn observe(&mut self, away: bool, cx: &mut Context<Self>) {
        if self.away != away {
            self.away = away;
            if !away {
                self.fresh = 0;
            }
        }
        self.load_visible(cx);
        cx.notify();
    }

    /// The positions the reader can currently see, widened by a screen of lookahead.
    fn window(&self) -> Range<usize> {
        let count = self.entries.len();
        if self.away {
            let top = self
                .list
                .logical_scroll_top()
                .item_ix
                .min(count.saturating_sub(1));
            top..(top + LOOKAHEAD).min(count)
        } else {
            count.saturating_sub(LOOKAHEAD)..count
        }
    }

    /// Load one block on demand, for the placeholder a reader can press.
    pub fn load_now(&mut self, block: i64, cx: &mut Context<Self>) {
        let Some(session) = self.session() else {
            return;
        };
        if !self.loading.insert(block) {
            return;
        }
        self.fetch(session, block, cx);
    }

    fn fetch(&mut self, session: String, block: i64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let reply = exchange(&Request::History {
                session: session.clone(),
                block: HistoryBlock::At(block),
            })
            .await;
            let _ = this.update(cx, |view, cx| {
                view.loading.remove(&block);
                // A session switch invalidates the request; its reply must not leak into it.
                if view.session().as_deref() != Some(session.as_str()) {
                    return;
                }
                match reply {
                    Ok(Reply::History(page)) => view.merge(page, cx),
                    Ok(Reply::Error { message }) => view.error = Some(message),
                    Ok(_) => {}
                    Err(error) => view.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn load_visible(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session() else {
            return;
        };
        let window = self.window();
        let mut gaps = self.entries[window]
            .iter()
            .filter_map(|entry| crate::history::gap_block(*entry));
        // Read the records nearest the reader: the newest block while following the tail, the
        // oldest one while scrolling back through the transcript.
        let block = if self.away {
            gaps.next()
        } else {
            gaps.next_back()
        };
        let Some(block) = block else {
            return;
        };
        if !self.loading.insert(block) {
            return;
        }
        self.fetch(session, block, cx);
    }

    fn merge(&mut self, page: History, cx: &mut Context<Self>) {
        let tail = self.transcript.tail();
        let arrived = page.items.iter().filter(|row| row.sequence >= tail).count();
        Rc::make_mut(&mut self.transcript).absorb(page);
        if self.away {
            self.fresh += arrived;
        }
        self.sync_entries(cx);
    }

    /// Rebuild the list's positions and keep the reader where they were reading.
    fn sync_entries(&mut self, cx: &mut Context<Self>) {
        let live = self
            .state
            .as_ref()
            .is_some_and(|snapshot| snapshot.session.is_some());
        let version = (self.transcript.version(), live);
        if self.structure == version {
            // The live turn grows between commits; its cached height must not clip new text.
            let count = self.entries.len();
            if count > 0 {
                self.list.remeasure_items(count - 1..count);
            }
            return;
        }
        let mut entries = self.transcript.entries();
        if live {
            entries.push(crate::history::Entry::Live);
        }
        let entries = Rc::new(entries);
        let previous = self.entries.clone();
        let top = self.list.logical_scroll_top();
        let anchor = previous.get(top.item_ix).copied();
        let offset = if matches!(anchor, Some(crate::history::Entry::Gap(_))) {
            px(0.)
        } else {
            top.offset_in_item
        };
        let following = !self.away;
        let prefix = common_prefix(&previous, &entries);
        if prefix == previous.len() {
            // New records only ever arrive at the end, so nothing the reader sees moves.
            self.list.splice(prefix..prefix, entries.len() - prefix);
            self.list.remeasure_items(prefix..entries.len());
        } else {
            let at = anchor.and_then(|anchor| resolve(&entries, &self.transcript, anchor));
            self.list
                .reset_with_uniform_height(entries.len(), px(HINT_HEIGHT));
            if let Some(at) = at
                && !following
            {
                self.list.scroll_to(ListOffset {
                    item_ix: at,
                    offset_in_item: offset,
                });
            }
        }
        self.entries = entries;
        self.structure = version;
        if following {
            self.list.scroll_to_end();
        }
        self.load_visible(cx);
    }

    fn request(&mut self, request: Request, clear: Option<String>, cx: &mut Context<Self>) {
        let poll = matches!(request, Request::State { .. });
        if !poll && self.busy {
            return;
        }
        self.generation += 1;
        let generation = self.generation;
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
                        let session_changed = previous != session;
                        if session_changed && (switching || previous.is_some()) {
                            view.drafts
                                .insert(previous, view.field.read(cx).text().to_owned());
                            let text = view.drafts.remove(&session).unwrap_or_default();
                            view.field.update(cx, |field, cx| field.set_text(text, cx));
                        }
                        let resume = switching
                            || session_changed
                            || matches!(
                                request,
                                Request::Apply {
                                    action: Action::Send { .. } | Action::Retry,
                                    ..
                                }
                            );
                        if session_changed {
                            view.transcript = Rc::default();
                            view.loading.clear();
                        }
                        if resume {
                            view.follow(cx);
                        }
                        if let Some(history) = state.history.take() {
                            let tail = view.transcript.tail();
                            let arrived = history
                                .items
                                .iter()
                                .filter(|row| row.sequence >= tail)
                                .count();
                            Rc::make_mut(&mut view.transcript).absorb(history);
                            if view.away {
                                view.fresh += arrived;
                            }
                            view.history_version = Some(state.history_version);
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
                        view.sync_entries(cx);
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
                    Ok(_) => {}
                    Err(error) => {
                        view.error = Some(error.to_string());
                    }
                }
                if view.generation == generation {
                    view.schedule_poll(cx);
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
        self.follow(cx);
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
            "latest" => self.follow(cx),
            "new" => self.apply(Action::New, cx),
            "cancel" => self.apply(Action::Cancel, cx),
            "retry" => {
                self.follow(cx);
                self.apply(Action::Retry, cx)
            }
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
