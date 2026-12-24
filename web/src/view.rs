use crate::{
    Browse, CancelTurn, ClearSelection, Commands, CopySelection, Edit, LineBreak, NewChat,
    Sessions, Steer, Submit, WithdrawNext, WithdrawSteering,
    client::{Picker, PreviewBlock, UiAction, Workbench, WorkbenchState},
    history::{Entry, Row, Speaker, Transcript},
    markdown::{selectable_code_block, selectable_markdown, selectable_tool_call_card},
    selection::EntryCursor,
};
use ely_gpui_component::{
    buttons::{Button, ButtonVariant, CopyButton, IconButton},
    chat::{
        MessageAvatar, MessageBubble, MessageFooter, MessageHeader, PromptInput, Role, StepState,
        StreamingCursor, SuggestionChips, WelcomeScreen,
    },
    data_display::{Badge, Tone},
    feedback::Alert,
    layout::{Page, Panel},
    navigation::{Command, CommandPalette},
    primitives::{FocusScope, IconName, Severity},
    shell::{StatusBar, StatusBarItem, Toolbar, ToolbarGroup},
    theme::{ActiveTheme, ControlSize, TextSize},
    typography::KbdCombo,
};
use gpui::{
    AnyElement, App, Context, Entity, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Render, SharedString, Styled, Window, canvas, div, px, relative,
};
use mf_protocol::chat::{SessionPhase as Phase, TurnFooter};

/// The conversation column the transcript centers in, and its horizontal padding.
const THREAD_MAX: f32 = 720.;
const THREAD_PADDING: f32 = 32.;

/// The footer the shared formatter chose for this width. The native side owns both variants,
/// so the browser only picks the one that fits instead of formatting rates itself.
fn turn_footer(footer: &TurnFooter, columns: u16) -> MessageFooter {
    let text = if columns >= footer.wide_at {
        &footer.full
    } else {
        &footer.compact
    };
    MessageFooter::new().fact(text.clone())
}

/// The transcript column's width in theme-font cells, the browser equivalent of a terminal's
/// column count. Measuring the footer text itself would need shaping; one em is enough to pick
/// between the two native variants.
fn footer_columns(window: &Window, cx: &App) -> u16 {
    let theme = cx.theme();
    let size = theme.text_size(TextSize::Xs).to_pixels(window.rem_size());
    let font = gpui::Font {
        family: theme.font_family.clone(),
        ..gpui::Font::default()
    };
    let font_id = window.text_system().resolve_font(&font);
    let Ok(em) = window.text_system().em_width(font_id, size) else {
        return u16::MAX;
    };
    if em <= px(0.) {
        return u16::MAX;
    }
    let width = (window.viewport_size().width.min(px(THREAD_MAX)) - px(THREAD_PADDING)).max(px(0.));
    let columns = (width / em).floor().clamp(0., f32::from(u16::MAX));
    columns as u16
}

/// The live turn, captured once per frame so the transcript list can render it by position.
#[derive(Default)]
struct LiveLane {
    submission: Option<String>,
    preview: Vec<PreviewBlock>,
    footer: Option<TurnFooter>,
    phase: Phase,
    detail: Option<String>,
    turn: bool,
    busy: bool,
}

impl LiveLane {
    fn capture(state: &WorkbenchState, busy: bool) -> Self {
        Self {
            submission: state.submission.clone(),
            preview: state.preview.clone(),
            footer: state.retained_footer.clone(),
            phase: state.phase,
            detail: state.detail.clone(),
            turn: state.turn.is_some(),
            busy,
        }
    }

    fn shows_reply(&self) -> bool {
        self.phase.running() || !self.preview.is_empty() || self.footer.is_some()
    }

    fn shows_notice(&self) -> bool {
        self.detail.is_some()
            || matches!(
                self.phase,
                Phase::Failed | Phase::Cancelled | Phase::Unsaved
            )
    }

    fn is_empty(&self) -> bool {
        self.submission.is_none() && !self.shows_reply() && !self.shows_notice()
    }
}

fn action(view: &Entity<Workbench>, key: &'static str, label: &'static str, busy: bool) -> Button {
    let view = view.clone();
    Button::new(key, label)
        .size(ControlSize::Sm)
        .disabled(busy)
        .on_click(move |_, window, cx| {
            view.update(cx, |view, cx| view.command(key, window, cx));
        })
}

/// CodeBlock folds after its first lines, hiding changes at the end of a running tool's output.
fn tool_output_preview(
    id: String,
    name: Option<&str>,
    output: SharedString,
    cursor: &EntryCursor,
    cx: &App,
) -> Panel {
    let theme = cx.theme();
    Panel::new(format!("{} / Output (latest)", name.unwrap_or("Tool")))
        .w_full()
        .min_w_0()
        .action(
            div()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(CopyButton::new(id, output.clone())),
        )
        .child(
            div()
                .px_3()
                .py_2()
                .bg(theme.colors.sunken)
                .font_family(theme.mono_family.clone())
                .text_size(theme.text_size(TextSize::Sm))
                .line_height(relative(1.55))
                .child(cursor.plain_text(output, "\n\n", cx)),
        )
}

fn live_lane(
    lane: &LiveLane,
    view: &Entity<Workbench>,
    columns: u16,
    cursor: &EntryCursor,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    cursor.selection().reset_entry_cache(i64::MAX);
    let mut column = div().w_full().flex().flex_col().gap_4();
    if let Some(text) = &lane.submission {
        column = column.child(MessageBubble::new(Role::User).child(cursor.plain_text(
            text.clone(),
            "\n\n",
            cx,
        )));
    }
    if lane.shows_reply() {
        let mut live = MessageBubble::new(Role::Assistant)
            .avatar(MessageAvatar::new(
                "live-mark",
                Role::Assistant,
                "Assistant",
            ))
            .header(MessageHeader::new(
                "live-author",
                match lane.phase {
                    Phase::Cancelled => "Assistant / Interrupted preview (not saved)",
                    Phase::Unsaved => "Assistant / Unsaved reply",
                    _ => "Assistant",
                },
            ));
        for (index, block) in lane.preview.iter().enumerate() {
            let id = format!("preview-{index}");
            live = live.child(match block {
                PreviewBlock::Text { text, .. } => {
                    selectable_markdown(id, text, cursor, window, cx)
                }
                PreviewBlock::ToolCall {
                    name, arguments, ..
                } => selectable_code_block(
                    id.into(),
                    Some(format!("{} / Arguments", name.as_deref().unwrap_or("Tool")).into()),
                    arguments.clone().into(),
                    cursor,
                    window,
                    cx,
                ),
                PreviewBlock::ToolOutput { name, output, .. } => {
                    tool_output_preview(id, name.as_deref(), output.clone().into(), cursor, cx)
                        .into_any_element()
                }
            });
        }
        // StreamingCursor drives continuous rAF frames; reserve it for waiting before any preview arrives.
        if lane.phase.running() && lane.preview.is_empty() {
            live = live.child(StreamingCursor::new("answer-cursor"));
        }
        if let Some(footer) = &lane.footer {
            live = live.footer(turn_footer(footer, columns));
        }
        column = column.child(live);
    }
    if lane.shows_notice() {
        let severity = match lane.phase {
            Phase::Failed => Severity::Danger,
            Phase::Unsaved | Phase::Cancelled => Severity::Warning,
            _ => Severity::Info,
        };
        let mut notice = Alert::new("turn-notice", severity, lane.phase.label());
        if let Some(detail) = &lane.detail {
            notice = notice.body(detail.clone());
        }
        if lane.phase == Phase::Unsaved {
            notice = notice
                .action(action(view, "save", "Save reply", lane.busy))
                .action(action(view, "discard", "Discard", lane.busy));
        } else if lane.turn && matches!(lane.phase, Phase::Failed | Phase::Cancelled) {
            notice = notice.action(action(view, "retry", "Retry turn", lane.busy));
        }
        column = column.child(notice);
    }
    thread(column.into_any_element())
}

/// Center a transcript position in the conversation column at the same width everywhere.
fn thread(child: AnyElement) -> AnyElement {
    div()
        .w_full()
        .flex()
        .justify_center()
        .child(
            div()
                .w_full()
                .max_w(px(720.))
                .px_4()
                .py_2()
                .flex()
                .flex_col()
                .gap_4()
                .child(child),
        )
        .into_any_element()
}

fn gap(block: i64, view: &Entity<Workbench>) -> AnyElement {
    let view = view.clone();
    thread(
        div()
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                Button::new(format!("load-{block}"), "Load earlier messages")
                    .variant(ButtonVariant::Ghost)
                    .size(ControlSize::Sm)
                    .on_click(move |_, _, cx| {
                        view.update(cx, |view, cx| view.load_now(block, cx));
                    }),
            )
            .into_any_element(),
    )
}

fn welcome(view: &Workbench, cx: &mut Context<Workbench>) -> AnyElement {
    let mut column = div().flex().flex_col().items_center().gap_3().child(
        div()
            .text_color(cx.theme().colors.fg_muted)
            .child("Start a conversation with your workflow."),
    );
    if view.field.read(cx).is_empty() {
        let entity = cx.entity();
        column = column.child(SuggestionChips::new(
            "starter",
            [("Hello!", IconName::MessageSquare)],
            move |_, window, cx| {
                entity.update(cx, |view, cx| {
                    view.field
                        .update(cx, |field, cx| field.set_text("Hello!", cx));
                    view.focus_editor(window, cx);
                });
            },
        ));
    }
    div()
        .flex_1()
        .min_h_0()
        .flex()
        .items_center()
        .justify_center()
        .child(WelcomeScreen::new("welcome", js_sys::Date::new_0().get_hours() as u8).child(column))
        .into_any_element()
}

impl Workbench {
    fn icon(
        &self,
        key: &'static str,
        icon: IconName,
        title: &'static str,
        cx: &Context<Self>,
    ) -> IconButton {
        IconButton::new(key, icon)
            .size(ControlSize::Sm)
            .tooltip(title)
            .on_click(cx.listener(move |this, _, window, cx| this.command(key, window, cx)))
    }

    fn badge(&self) -> Badge {
        let phase = self.phase();
        let tone = match phase {
            Phase::Ready => {
                return Badge::new(if self.state.is_some() {
                    "Ready"
                } else {
                    "Connecting"
                });
            }
            Phase::Running => Tone::Info,
            Phase::Succeeded => Tone::Success,
            Phase::Failed => Tone::Danger,
            Phase::Stopping | Phase::Cancelled | Phase::Unsaved => Tone::Warning,
        };
        Badge::new(phase.label()).tone(tone).dot()
    }

    fn message(
        transcript: &Transcript,
        row: &Row,
        columns: u16,
        cursor: &EntryCursor,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let (role, label) = match &row.speaker {
            Speaker::User => (Role::User, "You"),
            Speaker::Queued => (Role::User, "You / Follow-up"),
            Speaker::Steering => (Role::User, "You / Steering"),
            Speaker::System => (Role::System, "System"),
            Speaker::Assistant => (Role::Assistant, "Assistant"),
            Speaker::Tool { id } => {
                // The call's own card shows the result row. A block can start inside the
                // exchange, so an unpaired result keeps a card of its own.
                if transcript.paired(&row.turn, id) {
                    // The call's own card already shows this body; keep no empty row behind it.
                    return div().into_any_element();
                }
                return thread(selectable_tool_call_card(
                    format!("result-{}", row.id).into(),
                    "Tool output".into(),
                    StepState::Done,
                    Some(id.clone().into()),
                    None,
                    Some(row.text.clone().into()),
                    cursor,
                    window,
                    cx,
                ));
            }
        };
        let header = MessageHeader::new(format!("header-{}", row.id), label);
        let mut bubble = MessageBubble::new(role).header(header);
        if role == Role::Assistant {
            bubble = bubble.avatar(MessageAvatar::new(
                format!("avatar-{}", row.id),
                role,
                label,
            ));
        }
        if !row.text.is_empty() {
            bubble = if role == Role::Assistant {
                bubble.child(selectable_markdown(
                    format!("body-{}", row.id),
                    &row.text,
                    cursor,
                    window,
                    cx,
                ))
            } else {
                bubble.child(cursor.plain_text(row.text.clone(), "\n\n", cx))
            };
        }
        for call in &row.calls {
            let result = transcript.result(&row.turn, &call.id);
            let status = match (result.is_some(), transcript.complete()) {
                (true, _) | (false, true) => StepState::Done,
                (false, false) => StepState::Waiting,
            };
            let (summary, result_text) = match (result, transcript.complete()) {
                (Some(result), _) => ("Output recorded", Some(result.text.clone().into())),
                (None, true) => ("No output recorded", None),
                (None, false) => ("Result not loaded", None),
            };
            bubble = bubble.child(selectable_tool_call_card(
                format!("tool-{}-{}", row.id, call.id).into(),
                call.name.clone().into(),
                status,
                Some(summary.into()),
                Some(call.arguments.clone().into()),
                result_text,
                cursor,
                window,
                cx,
            ));
        }
        if let Some(footer) = &row.footer {
            bubble = bubble.footer(turn_footer(footer, columns));
        }
        thread(bubble.into_any_element())
    }

    fn conversation(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(state) = self.state.as_deref() else {
            return div().flex_1().min_h_0().into_any_element();
        };
        if state.session.is_none() && self.transcript.is_empty() {
            return welcome(self, cx);
        }
        let list_view = cx.entity();
        let pill_view = list_view.clone();
        let gap_view = list_view.clone();
        let transcript = self.transcript.clone();
        let entries = self.entries.clone();
        let lane = LiveLane::capture(state, self.busy);
        let columns = footer_columns(window, cx);
        let list = self.list.clone();
        let selection = self.selection.clone();
        let paint_selection = selection.clone();
        let transcript_view = div()
            .id("transcript-viewport")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .relative()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|view, event: &gpui::MouseDownEvent, window, cx| {
                    let changed = view.selection.mouse_down(
                        event.position,
                        event.click_count,
                        event.modifiers.shift,
                    );
                    if view.selection.has_selection() {
                        window.focus(&view.root, cx);
                    }
                    if changed {
                        cx.notify();
                    }
                }),
            )
            .on_mouse_move(cx.listener(|view, event: &gpui::MouseMoveEvent, _, cx| {
                if view.selection.mouse_move(event.position, event.dragging()) {
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|view, _, window, cx| {
                    if view.selection.mouse_up() {
                        window.focus(&view.root, cx);
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|view, _, window, cx| {
                    if view.selection.mouse_up() {
                        window.focus(&view.root, cx);
                        cx.notify();
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|view, _, _, cx| {
                    if view.copy_selection(cx) {
                        cx.stop_propagation();
                    }
                }),
            )
            .child(
                canvas(
                    move |_bounds, _window, _cx| {
                        paint_selection.begin_paint();
                    },
                    |_, _, _, _| {},
                )
                .w_full()
                .h(px(0.)),
            )
            .child(
                gpui::list(list, move |ix, window, cx| match entries.get(ix).copied() {
                    Some(Entry::Row(sequence)) => transcript.row(sequence).map_or_else(
                        || thread(div().into_any_element()),
                        |row| {
                            let cursor = selection.cursor(sequence);
                            Workbench::message(&transcript, row, columns, &cursor, window, cx)
                        },
                    ),
                    Some(Entry::Gap(block)) => gap(block, &gap_view),
                    Some(Entry::Live) => {
                        if lane.is_empty() {
                            thread(div().into_any_element())
                        } else {
                            let cursor = selection.cursor(i64::MAX);
                            live_lane(&lane, &list_view, columns, &cursor, window, cx)
                        }
                    }
                    None => thread(div().into_any_element()),
                })
                .flex_1()
                .min_h_0()
                .w_full(),
            );
        let pill = self.away.then(|| {
            let label = match self.fresh {
                0 => "Latest".to_owned(),
                1 => "1 new message".to_owned(),
                fresh => format!("{fresh} new messages"),
            };
            let target = pill_view.clone();
            div()
                .absolute()
                .bottom_4()
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    Button::new("latest", label)
                        .variant(ButtonVariant::Secondary)
                        .size(ControlSize::Sm)
                        .icon(IconName::ArrowDown)
                        .on_click(move |_, window, cx| {
                            target.update(cx, |view, cx| {
                                view.command("latest", window, cx);
                            });
                        }),
                )
        });
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(transcript_view)
            .children(pill)
            .into_any_element()
    }

    fn composer(&self, cx: &Context<Self>) -> AnyElement {
        let phase = self.phase();
        let state = self.state.as_deref();
        let mut prompt = PromptInput::new("prompt", &self.field, {
            let view = cx.entity();
            move |_, cx| view.update(cx, |v, cx| v.send(false, cx))
        })
        .tool(self.icon("commands", IconName::Command, "Commands (Ctrl+P)", cx))
        .tool(
            self.icon("sessions", IconName::History, "Switch session (Ctrl+S)", cx)
                .disabled(phase.running() || phase == Phase::Unsaved),
        );
        if phase == Phase::Running {
            prompt = prompt.tool(self.icon("cancel", IconName::Square, "Cancel turn (Ctrl+C)", cx));
        }
        if state.is_some_and(|s| s.can_steer) {
            prompt =
                prompt.tool(self.icon("steer", IconName::GitBranch, "Steer this turn (Alt+S)", cx));
        }
        if let Some(s) = state
            && (!s.followups.is_empty() || !s.steering.is_empty())
        {
            let mut pending = div().flex().flex_col().gap_1();
            for (label, list) in [("Next turn", &s.followups), ("Steering", &s.steering)] {
                for text in list.iter().rev().take(2).rev() {
                    pending = pending.child(
                        div()
                            .flex()
                            .gap_2()
                            .child(Badge::new(label))
                            .child(text.clone()),
                    );
                }
            }
            prompt = prompt.above(pending);
        }
        let hint = div()
            .flex()
            .items_center()
            .justify_end()
            .gap_2()
            .text_color(cx.theme().colors.fg_muted)
            .text_size(cx.theme().text_size(TextSize::Xs))
            .child(KbdCombo::new("enter"))
            .child("new line")
            .child(KbdCombo::new("alt-enter"))
            .child(if phase.running() {
                "queue next turn"
            } else {
                "send"
            });
        div()
            .flex_none()
            .px_4()
            .pb_3()
            .w_full()
            .flex()
            .justify_center()
            .child(
                div()
                    .key_context("MfEditor")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|view, _, _, cx| {
                            if view.selection.has_selection() {
                                view.selection.clear_selection();
                                cx.notify();
                            }
                        }),
                    )
                    .w_full()
                    .max_w(px(640.))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(prompt)
                    .child(hint),
            )
            .into_any_element()
    }

    fn palette(&self, which: Picker, cx: &Context<Self>) -> CommandPalette {
        let dismiss = cx.entity();
        let run = cx.entity();
        let mut commands = vec![];
        let group = match which {
            Picker::Commands => {
                if self.phase() == Phase::Unsaved {
                    commands.extend([
                        Command::new("save", "Save retained result"),
                        Command::new("discard", "Discard retained result"),
                    ]);
                } else if self.phase().running() {
                    if self.phase() == Phase::Running {
                        commands.push(Command::new("cancel", "Cancel active turn").keys("ctrl-c"));
                    }
                    if let Some(s) = &self.state {
                        if !s.followups.is_empty() {
                            commands.push(
                                Command::new("withdraw", "Withdraw newest follow-up")
                                    .keys("alt-up"),
                            );
                        }
                        if !s.steering.is_empty() {
                            commands.push(
                                Command::new("unsteer", "Withdraw newest steering")
                                    .keys("alt-down"),
                            );
                        }
                    }
                } else {
                    commands.extend([
                        Command::new("new", "New conversation").keys("ctrl-n"),
                        Command::new("sessions", "Switch session").keys("ctrl-s"),
                    ]);
                    if self.state.as_ref().is_some_and(|s| s.turn.is_some())
                        && matches!(self.phase(), Phase::Failed | Phase::Cancelled)
                    {
                        commands.push(Command::new("retry", "Retry as a fresh turn"));
                    }
                }
                if self.reading_past() {
                    commands.push(Command::new("latest", "Jump to the latest messages"));
                }
                "Workbench"
            }
            Picker::Sessions => {
                commands.extend(self.sessions.iter().map(|s| {
                    Command::new(format!("session:{}", s.id), s.title.clone())
                        .icon(IconName::MessageSquare)
                }));
                if self.next.is_some() {
                    commands.push(Command::new("next-page", "Load more sessions"));
                }
                "Saved sessions"
            }
        };
        CommandPalette::new(
            match which {
                Picker::Commands => "command-picker",
                Picker::Sessions => "session-picker",
            },
            move |window, cx| {
                dismiss.update(cx, |v, cx| {
                    v.picker = None;
                    v.focus_editor(window, cx);
                })
            },
        )
        .group(group, commands)
        .on_run(move |key, window, cx| run.update(cx, |v, cx| v.command(key, window, cx)))
    }
}

impl Render for Workbench {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let colors = theme.colors.clone();
        let family = theme.font_family.clone();
        let phase = self.phase();
        let state = self.state.as_deref();
        let title = state
            .and_then(|s| s.session.as_ref())
            .map_or("New conversation", |s| &s.title);
        let flow = state.map_or("Local workflow", |s| &s.workflow);
        let locked = phase.running() || phase == Phase::Unsaved;
        let bar = Toolbar::new()
            .child(
                ToolbarGroup::new()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .px_2()
                            .child("miniflow"),
                    )
                    .child(Badge::new("Chat")),
            )
            .child(div().flex_1())
            .child(
                ToolbarGroup::new()
                    .child(
                        self.icon("new", IconName::SquarePen, "New conversation (Ctrl+N)", cx)
                            .disabled(locked),
                    )
                    .child(
                        self.icon("sessions", IconName::History, "Saved sessions (Ctrl+S)", cx)
                            .disabled(locked),
                    )
                    .child(self.icon("commands", IconName::Command, "Commands (Ctrl+P)", cx)),
            );
        // Page keeps the title and its action on one row, which clips the badge on narrow viewports.
        let heading = if window.viewport_size().width < px(640.) {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .px_4()
                .pt_6()
                .pb_4()
                .border_b_1()
                .border_color(colors.border)
                .child(
                    div()
                        .text_size(theme.text_size(TextSize::Xl))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title.to_owned()),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .min_w_0()
                                .text_size(theme.text_size(TextSize::Md))
                                .text_color(colors.fg_muted)
                                .child(flow.to_owned()),
                        )
                        .child(self.badge()),
                )
                .into_any_element()
        } else {
            Page::new(title.to_owned())
                .subtitle(flow.to_owned())
                .action(self.badge())
                .into_any_element()
        };
        let main = div()
            .min_w_0()
            .min_h_0()
            .h_full()
            .flex_1()
            .flex()
            .flex_col()
            .child(heading)
            .child(self.conversation(window, cx))
            .children(self.error.as_ref().map(|e| {
                div()
                    .px_4()
                    .child(Alert::new("host-error", Severity::Warning, "Workbench").body(e.clone()))
            }))
            .child(self.composer(cx));
        let body = div().relative().min_h_0().flex_1().flex().child(main);
        let browse = self.root.is_focused(window);
        let status = StatusBar::new()
            .left(
                StatusBarItem::new("workflow")
                    .icon(IconName::Workflow)
                    .label(flow.to_owned()),
            )
            .right(
                StatusBarItem::new("mode").label(if let Some(notice) = &self.copy_notice {
                    notice.clone()
                } else if browse {
                    "Browse / i to edit".to_owned()
                } else {
                    "Edit / Esc to browse".to_owned()
                }),
            );
        let content = div()
            .track_focus(&self.root)
            .key_context(if browse {
                "MfWorkbench MfBrowse"
            } else {
                "MfWorkbench"
            })
            .size_full()
            .flex()
            .flex_col()
            .child(bar)
            .child(body)
            .child(status)
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|view, _, _, cx| {
                    view.copy_selection(cx);
                }),
            )
            .on_action(cx.listener(|v, _: &LineBreak, _, cx| {
                v.field.update(cx, |f, cx| f.insert("\n", cx));
            }))
            .on_action(cx.listener(|v, _: &Submit, _, cx| v.send(false, cx)))
            .on_action(cx.listener(|v, _: &Steer, _, cx| v.send(true, cx)))
            .on_action(cx.listener(|v, _: &WithdrawNext, _, cx| {
                v.apply(UiAction::Withdraw { steering: false }, cx)
            }))
            .on_action(cx.listener(|v, _: &WithdrawSteering, _, cx| {
                v.apply(UiAction::Withdraw { steering: true }, cx)
            }))
            .on_action(cx.listener(|v, _: &CancelTurn, _, cx| {
                if v.selection.has_selection() {
                    v.copy_selection(cx);
                    return;
                }
                v.apply(UiAction::Cancel, cx);
            }))
            .on_action(cx.listener(|v, _: &Commands, _, cx| v.show_picker(Picker::Commands, cx)))
            .on_action(cx.listener(|v, _: &NewChat, _, cx| v.apply(UiAction::New, cx)))
            .on_action(cx.listener(|v, _: &Sessions, _, cx| v.show_picker(Picker::Sessions, cx)))
            .on_action(cx.listener(|v, _: &Browse, w, cx| {
                w.focus(&v.root, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|v, _: &Edit, w, cx| {
                v.selection.clear_selection();
                v.focus_editor(w, cx);
            }))
            .on_action(cx.listener(|v, _: &CopySelection, _, cx| {
                v.copy_selection(cx);
            }))
            .on_action(cx.listener(|v, _: &ClearSelection, _, cx| {
                if v.selection.has_selection() {
                    v.selection.clear_selection();
                    cx.notify();
                }
            }));
        FocusScope::new(&self.scope)
            .root()
            .size_full()
            .bg(colors.bg)
            .text_color(colors.fg)
            .font_family(family)
            .child(
                div()
                    .relative()
                    .size_full()
                    .key_context(if phase.running() {
                        "MfRunning"
                    } else {
                        "MfIdle"
                    })
                    .child(content)
                    .children(self.picker.map(|p| self.palette(p, cx))),
            )
    }
}
