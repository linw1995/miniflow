use crate::{
    Browse, CancelTurn, Commands, Edit, LineBreak, NewChat, Sessions, Steer, Submit, WithdrawNext,
    WithdrawSteering,
    client::{Picker, Workbench},
};
use ely_gpui_component::{
    agent::ToolCallCard,
    buttons::{Button, IconButton},
    chat::{
        CodeBlock, MessageAvatar, MessageBubble, MessageFooter, MessageHeader, PromptInput, Role,
        StepState, StreamingCursor, SuggestionChips, WelcomeScreen,
    },
    data_display::{Badge, Tone},
    documents::MarkdownRenderer,
    feedback::Alert,
    layout::Page,
    navigation::{Command, CommandPalette},
    primitives::{FocusScope, IconName, Severity},
    shell::{StatusBar, StatusBarItem, Toolbar, ToolbarGroup},
    theme::{ActiveTheme, ControlSize, TextSize},
    typography::KbdCombo,
};
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, Render,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use mf_web_protocol::{Action, Phase, Row, Speaker};

fn assistant_markdown(id: String, source: String) -> MarkdownRenderer {
    // The live snapshot is already a growing prefix. Use the same renderer and link policy
    // as history; Ely's StreamingMarkdown does not expose its link handler.
    MarkdownRenderer::new(id, source)
        .code(|id, language, text| {
            let block = CodeBlock::new(id, text);
            match language {
                Some(language) => block.language(language),
                None => block,
            }
            .into_any_element()
        })
        .on_link(|link, _, _| {
            if let Ok(url) = web_sys::Url::new(link)
                && matches!(url.protocol().as_str(), "http:" | "https:")
                && let Some(window) = web_sys::window()
            {
                let _ = window.open_with_url_and_target_and_features(
                    &url.href(),
                    "_blank",
                    "noopener,noreferrer",
                );
            }
        })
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

    fn message(&self, row: &Row) -> MessageBubble {
        let (role, label) = match &row.speaker {
            Speaker::User => (Role::User, "You"),
            Speaker::Queued => (Role::User, "You / Follow-up"),
            Speaker::Steering => (Role::User, "You / Steering"),
            Speaker::System => (Role::System, "System"),
            Speaker::Assistant => (Role::Assistant, "Assistant"),
            Speaker::Tool { .. } => (Role::System, "Tool output"),
        };
        let mut header = MessageHeader::new(format!("header-{}", row.id), label);
        let mut bubble = MessageBubble::new(role);
        if role == Role::Assistant
            && self
                .history
                .items
                .iter()
                .rfind(|r| r.turn == row.turn && matches!(r.speaker, Speaker::Assistant))
                .is_some_and(|r| r.id == row.id)
        {
            // With multiple model calls there is no reliable message-to-call mapping.
            let mut primary = self.history.calls.iter().filter(|c| {
                c.turn == row.turn && matches!(c.purpose.as_deref(), None | Some("conversation"))
            });
            if let Some(call) = primary.next()
                && primary.next().is_none()
            {
                header = header.model(call.model.clone());
                let mut footer = MessageFooter::new();
                if let Some(tokens) = call.total_tokens {
                    footer = footer.fact(format!("{tokens} tokens"));
                }
                if let Some(us) = call.elapsed_us {
                    footer = footer.fact(format!("{:.2} s", us as f64 / 1_000_000.));
                }
                if call.total_tokens.is_some() || call.elapsed_us.is_some() {
                    bubble = bubble.footer(footer);
                }
            }
        }
        bubble = bubble.header(header);
        if role == Role::Assistant {
            bubble = bubble.avatar(MessageAvatar::new(
                format!("avatar-{}", row.id),
                role,
                label,
            ));
        }
        if !row.text.is_empty() {
            bubble = if role == Role::Assistant {
                bubble.child(assistant_markdown(
                    format!("body-{}", row.id),
                    row.text.clone(),
                ))
            } else {
                bubble.child(row.text.clone())
            };
        }
        for call in &row.calls {
            let result = self.history.items.iter().find(|r| {
                r.turn == row.turn && matches!(&r.speaker, Speaker::Tool { id } if id == &call.id)
            });
            let mut card = ToolCallCard::new(
                format!("tool-{}-{}", row.id, call.id),
                call.name.clone(),
                if result.is_some() {
                    StepState::Done
                } else {
                    StepState::Waiting
                },
            )
            .arguments(call.arguments.clone());
            if let Some(result) = result {
                card = card.summary("Output recorded").result(result.text.clone());
            }
            bubble = bubble.child(card);
        }
        bubble
    }

    fn conversation(&self, cx: &Context<Self>) -> AnyElement {
        let state = self.state.as_deref();
        let phase = self.phase();
        let mut column = div()
            .w_full()
            .max_w(px(720.))
            .flex()
            .flex_col()
            .gap_4()
            .px_4()
            .py_5();
        if self.history.earlier {
            column = column
                .child(MessageBubble::new(Role::System).child("Showing the latest 40 messages."));
        }
        for row in &self.history.items {
            if matches!(&row.speaker, Speaker::Tool { id } if self.history.items.iter().any(|r| r.turn == row.turn && r.calls.iter().any(|c| &c.id == id)))
            {
                continue;
            }
            column = column.child(self.message(row));
        }
        if let Some(s) = state {
            if let Some(text) = &s.submission {
                column = column.child(MessageBubble::new(Role::User).child(text.clone()));
            }
            if phase.running() || !s.preview.is_empty() {
                let mut live = MessageBubble::new(Role::Assistant)
                    .avatar(MessageAvatar::new(
                        "live-mark",
                        Role::Assistant,
                        "Assistant",
                    ))
                    .header(MessageHeader::new(
                        "live-author",
                        match phase {
                            Phase::Cancelled => "Assistant / Interrupted preview (not saved)",
                            Phase::Unsaved => "Assistant / Unsaved reply",
                            _ => "Assistant",
                        },
                    ));
                for (index, text) in s.preview.iter().enumerate() {
                    live = live.child(assistant_markdown(
                        format!("preview-{}-{index}", s.turn.as_deref().unwrap_or_default()),
                        text.clone(),
                    ));
                }
                if phase.running() {
                    live = live.child(StreamingCursor::new("answer-cursor"));
                }
                column = column.child(live);
            }
            if s.detail.is_some()
                || matches!(phase, Phase::Failed | Phase::Cancelled | Phase::Unsaved)
            {
                let severity = match phase {
                    Phase::Failed => Severity::Danger,
                    Phase::Unsaved | Phase::Cancelled => Severity::Warning,
                    _ => Severity::Info,
                };
                let mut notice = Alert::new("turn-notice", severity, phase.label());
                if let Some(detail) = &s.detail {
                    notice = notice.body(detail.clone());
                }
                let button = |key: &'static str, label: &'static str| {
                    Button::new(key, label)
                        .size(ControlSize::Sm)
                        .disabled(self.busy)
                        .on_click(cx.listener(move |v, _, w, cx| v.command(key, w, cx)))
                };
                if phase == Phase::Unsaved {
                    notice = notice
                        .action(button("save", "Save reply"))
                        .action(button("discard", "Discard"));
                } else if s.turn.is_some() && matches!(phase, Phase::Failed | Phase::Cancelled) {
                    notice = notice.action(button("retry", "Retry turn"));
                }
                column = column.child(notice);
            }
        }
        if self.history.items.is_empty() && state.is_some_and(|s| s.session.is_none()) {
            let mut welcome = div().flex().flex_col().items_center().gap_3().child(
                div()
                    .text_color(cx.theme().colors.fg_muted)
                    .child("Start a conversation with your workflow."),
            );
            if self.field.read(cx).is_empty() {
                let view = cx.entity();
                welcome = welcome.child(SuggestionChips::new(
                    "starter",
                    [("Hello!", IconName::MessageSquare)],
                    move |_, window, cx| {
                        view.update(cx, |v, cx| {
                            v.field.update(cx, |field, cx| field.set_text("Hello!", cx));
                            v.focus_editor(window, cx);
                        })
                    },
                ));
            }
            return div()
                .flex_1()
                .min_h_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    WelcomeScreen::new("welcome", js_sys::Date::new_0().get_hours() as u8)
                        .child(welcome),
                )
                .into_any_element();
        }
        div()
            .id("transcript")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .child(div().w_full().flex().justify_center().child(column))
            .text_color(cx.theme().colors.fg)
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
            .child(self.conversation(cx))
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
            .right(StatusBarItem::new("mode").label(if browse {
                "Browse / i to edit"
            } else {
                "Edit / Esc to browse"
            }));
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
            .on_action(cx.listener(|v, _: &LineBreak, _, cx| {
                v.field.update(cx, |f, cx| f.insert("\n", cx));
            }))
            .on_action(cx.listener(|v, _: &Submit, _, cx| v.send(false, cx)))
            .on_action(cx.listener(|v, _: &Steer, _, cx| v.send(true, cx)))
            .on_action(cx.listener(|v, _: &WithdrawNext, _, cx| {
                v.apply(Action::Withdraw { steering: false }, cx)
            }))
            .on_action(cx.listener(|v, _: &WithdrawSteering, _, cx| {
                v.apply(Action::Withdraw { steering: true }, cx)
            }))
            .on_action(cx.listener(|v, _: &CancelTurn, _, cx| v.apply(Action::Cancel, cx)))
            .on_action(cx.listener(|v, _: &Commands, _, cx| v.show_picker(Picker::Commands, cx)))
            .on_action(cx.listener(|v, _: &NewChat, _, cx| v.apply(Action::New, cx)))
            .on_action(cx.listener(|v, _: &Sessions, _, cx| v.show_picker(Picker::Sessions, cx)))
            .on_action(cx.listener(|v, _: &Browse, w, cx| {
                w.focus(&v.root, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|v, _: &Edit, w, cx| v.focus_editor(w, cx)));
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
