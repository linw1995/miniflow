//! Selectable Markdown, CodeBlock, and ToolCallCard components for the GPUI web chat.
//!
//! Visual styling mirrors `ely-gpui-component` while registering every text segment with
//! [`EntryCursor`] so users can drag-select across paragraphs, code blocks, tool cards,
//! and messages.

use crate::selection::EntryCursor;
use ely_gpui_component::{
    buttons::{Button, ButtonVariant, CopyButton},
    chat::StepState,
    primitives::{Disclosure, Icon, IconName, Severity},
    theme::{ActiveTheme, ControlSize, IconSize, Radius, TextSize},
    typography::Ellipsis,
};
use gpui::{
    AnyElement, App, ElementId, FontStyle, FontWeight, HighlightStyle, InteractiveElement,
    IntoElement, MouseButton, ParentElement, SharedString, StatefulInteractiveElement,
    StrikethroughStyle, Styled, UnderlineStyle, Window, div, prelude::*, px, relative,
    transparent_black,
};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::{ops::Range, rc::Rc};

const FOLD_AFTER: usize = 14;

fn fold_at(code: &str, lines: usize) -> Option<usize> {
    code.match_indices('\n')
        .nth(lines.checked_sub(1)?)
        .map(|(at, _)| at)
        .filter(|at| code[at + 1..].contains(|c: char| !c.is_whitespace()))
}

/// Render a code block with copy button, optional folding, and selectable monospace text.
pub fn selectable_code_block(
    id: ElementId,
    language: Option<SharedString>,
    code: SharedString,
    cursor: &EntryCursor,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let open = window.use_keyed_state((id.clone(), "open"), cx, |_, _| false);
    let opened = *open.read(cx);
    let theme = cx.theme();
    let colors = theme.colors.clone();
    let trimmed = code.trim_end_matches('\n').to_string();
    let fold = fold_at(&trimmed, FOLD_AFTER).filter(|_| !opened);
    let hidden = fold.map(|at| trimmed[at..].lines().count() - 1);
    let shown: SharedString = fold
        .map_or(trimmed.as_str(), |at| &trimmed[..at])
        .to_owned()
        .into();
    let lines = trimmed.lines().count();
    let toggle = open.clone();
    let code_element = cursor.plain_text(shown, "\n\n", cx);

    div()
        .flex()
        .flex_col()
        .rounded(theme.radius(Radius::Md))
        .border_1()
        .border_color(colors.border)
        .bg(colors.sunken)
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .pl_3()
                .pr_1()
                .py_0p5()
                .border_b_1()
                .border_color(colors.border)
                .child(
                    div()
                        .flex_1()
                        .text_size(theme.text_size(TextSize::Xs))
                        .text_color(colors.fg_subtle)
                        .child(language.unwrap_or_else(|| "code".into())),
                )
                .child(
                    div()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(CopyButton::new((id.clone(), "copy"), trimmed)),
                ),
        )
        .child(
            div()
                .id((id.clone(), "code"))
                .overflow_x_scroll()
                .px_3()
                .py_2()
                .font_family(theme.mono_family.clone())
                .text_size(theme.text_size(TextSize::Sm))
                .line_height(relative(1.55))
                .text_color(colors.syntax.variable)
                .whitespace_nowrap()
                .child(code_element),
        )
        .when(lines > FOLD_AFTER, |block| {
            block.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_1()
                    .py_0p5()
                    .border_t_1()
                    .border_color(colors.border)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        Button::new(
                            (id.clone(), "fold"),
                            match hidden {
                                Some(hidden) => format!("Show {hidden} more lines"),
                                None => "Show less".to_string(),
                            },
                        )
                        .variant(ButtonVariant::Ghost)
                        .size(ControlSize::Sm)
                        .on_click(move |_, _, cx| {
                            toggle.update(cx, |open, cx| {
                                *open = !*open;
                                cx.notify();
                            })
                        }),
                    )
                    .child(Disclosure::new((id.clone(), "chevron"), opened)),
            )
        })
        .into_any_element()
}

/// Render a collapsible tool call card whose expanded arguments and result are selectable.
#[allow(clippy::too_many_arguments)]
pub fn selectable_tool_call_card(
    id: ElementId,
    name: SharedString,
    status: StepState,
    summary: Option<SharedString>,
    arguments: Option<SharedString>,
    result: Option<SharedString>,
    cursor: &EntryCursor,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let state = window.use_keyed_state((id.clone(), "open"), cx, |_, _| false);
    let open = *state.read(cx);
    let opens = arguments.is_some() || result.is_some();
    let failed = status == StepState::Failed;
    let (colors, radius_md, text_xs, text_sm, mono_family) = {
        let theme = cx.theme();
        (
            theme.colors.clone(),
            theme.radius(Radius::Md),
            theme.text_size(TextSize::Xs),
            theme.text_size(TextSize::Sm),
            theme.mono_family.clone(),
        )
    };
    let mark = match status {
        StepState::Done => Icon::new(IconName::Check)
            .size(IconSize::Sm)
            .color(Severity::Success.color(&colors)),
        StepState::Failed => Icon::new(IconName::CircleAlert)
            .size(IconSize::Sm)
            .color(Severity::Danger.color(&colors)),
        _ => Icon::new(IconName::Circle)
            .size(IconSize::Sm)
            .color(colors.fg_subtle),
    };
    let label = |text: &'static str| {
        div()
            .text_size(text_xs)
            .font_weight(FontWeight::MEDIUM)
            .text_color(colors.fg_subtle)
            .child(text)
    };
    let toggle = opens.then_some(state);
    let header = div()
        .id((id.clone(), "header"))
        .w_full()
        .flex()
        .items_center()
        .gap_2()
        .px_3()
        .py_2()
        .rounded(radius_md)
        .border_1()
        .border_color(transparent_black())
        .when_some(toggle, |row, state| {
            row.cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
                .on_click(move |_, _, cx| {
                    state.update(cx, |open, cx| {
                        *open = !*open;
                        cx.notify();
                    })
                })
        })
        .child(mark)
        .child(
            div()
                .min_w_0()
                .font_family(mono_family)
                .text_color(colors.fg)
                .child(Ellipsis::new(name)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_color(colors.fg_muted)
                .children(summary.map(Ellipsis::new)),
        )
        .when(opens, |row| {
            row.child(Disclosure::new((id.clone(), "chevron"), open).size(IconSize::Sm))
        });

    let body = if open && opens {
        let mut inner = div().flex().flex_col().gap_2().px_3().pt_1().pb_3();
        if let Some(json) = arguments {
            let block = selectable_code_block(
                (id.clone(), "arguments").into(),
                Some("json".into()),
                json,
                cursor,
                window,
                cx,
            );
            inner = inner.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(label("Arguments"))
                    .child(block),
            );
        }
        if let Some(text) = result {
            let content = if failed {
                div()
                    .text_color(Severity::Danger.color(&colors))
                    .child(cursor.plain_text(text, "\n\n", cx))
                    .into_any_element()
            } else {
                selectable_code_block(
                    (id.clone(), "result").into(),
                    None,
                    text,
                    cursor,
                    window,
                    cx,
                )
            };
            inner = inner.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(label(if failed { "Error" } else { "Result" }))
                    .child(content),
            );
        }
        Some(inner)
    } else {
        None
    };

    div()
        .rounded(radius_md)
        .border_1()
        .border_color(colors.border)
        .bg(colors.surface)
        .text_size(text_sm)
        .child(header)
        .children(body)
        .into_any_element()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InlineStyle {
    Strong,
    Emphasis,
    Strike,
    Code,
    Link,
}

#[derive(Default)]
struct InlineRun {
    text: String,
    styles: Vec<(Range<usize>, InlineStyle)>,
    links: Vec<(Range<usize>, String)>,
}

enum MdBlock {
    Paragraph(InlineRun),
    Heading(u8, InlineRun),
    Quote(Vec<MdBlock>),
    Code {
        language: Option<String>,
        text: String,
    },
    List {
        start: Option<u64>,
        items: Vec<(Option<bool>, Vec<MdBlock>)>,
    },
    Table {
        aligns: Vec<Alignment>,
        head: Vec<InlineRun>,
        rows: Vec<Vec<InlineRun>>,
    },
    Rule,
}

enum Container {
    Root(Vec<MdBlock>),
    Quote(Vec<MdBlock>),
    List {
        start: Option<u64>,
        items: Vec<(Option<bool>, Vec<MdBlock>)>,
    },
    Item {
        task: Option<bool>,
        blocks: Vec<MdBlock>,
    },
    Paragraph(InlineRun),
    Heading(u8, InlineRun),
    Code {
        language: Option<String>,
        text: String,
    },
    Table {
        aligns: Vec<Alignment>,
        head: Vec<InlineRun>,
        rows: Vec<Vec<InlineRun>>,
        in_head: bool,
        current_row: Vec<InlineRun>,
    },
    TableCell(InlineRun),
}

fn push_block(stack: &mut [Container], block: MdBlock) {
    match stack.last_mut() {
        Some(Container::Root(blocks))
        | Some(Container::Quote(blocks))
        | Some(Container::Item { blocks, .. }) => blocks.push(block),
        _ => {}
    }
}

fn current_inline(stack: &mut [Container]) -> Option<&mut InlineRun> {
    for container in stack.iter_mut().rev() {
        match container {
            Container::Paragraph(inline)
            | Container::Heading(_, inline)
            | Container::TableCell(inline) => return Some(inline),
            Container::Code { .. } => return None,
            _ => {}
        }
    }
    None
}

fn parse_markdown(source: &str) -> Vec<MdBlock> {
    let options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_TABLES;
    let parser = Parser::new_ext(source, options);
    let mut stack = vec![Container::Root(Vec::new())];
    let mut style_marks: Vec<(InlineStyle, usize, Option<String>)> = Vec::new();

    for event in parser {
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => stack.push(Container::Paragraph(InlineRun::default())),
                Tag::Heading { level, .. } => {
                    let depth = match level {
                        HeadingLevel::H1 => 1,
                        HeadingLevel::H2 => 2,
                        HeadingLevel::H3 => 3,
                        HeadingLevel::H4 => 4,
                        HeadingLevel::H5 => 5,
                        HeadingLevel::H6 => 6,
                    };
                    stack.push(Container::Heading(depth, InlineRun::default()));
                }
                Tag::BlockQuote(_) => stack.push(Container::Quote(Vec::new())),
                Tag::CodeBlock(kind) => {
                    let language = match kind {
                        CodeBlockKind::Fenced(lang) => {
                            let name = lang.split_whitespace().next().unwrap_or_default();
                            (!name.is_empty()).then(|| name.to_owned())
                        }
                        CodeBlockKind::Indented => None,
                    };
                    stack.push(Container::Code {
                        language,
                        text: String::new(),
                    });
                }
                Tag::List(start) => stack.push(Container::List {
                    start,
                    items: Vec::new(),
                }),
                Tag::Item => stack.push(Container::Item {
                    task: None,
                    blocks: Vec::new(),
                }),
                Tag::Table(aligns) => stack.push(Container::Table {
                    aligns,
                    head: Vec::new(),
                    rows: Vec::new(),
                    in_head: false,
                    current_row: Vec::new(),
                }),
                Tag::TableHead => {
                    if let Some(Container::Table { in_head, .. }) = stack.last_mut() {
                        *in_head = true;
                    }
                }
                Tag::TableRow => {
                    if let Some(Container::Table { current_row, .. }) = stack.last_mut() {
                        current_row.clear();
                    }
                }
                Tag::TableCell => stack.push(Container::TableCell(InlineRun::default())),
                Tag::Strong => {
                    let start = current_inline(&mut stack).map_or(0, |i| i.text.len());
                    style_marks.push((InlineStyle::Strong, start, None));
                }
                Tag::Emphasis => {
                    let start = current_inline(&mut stack).map_or(0, |i| i.text.len());
                    style_marks.push((InlineStyle::Emphasis, start, None));
                }
                Tag::Strikethrough => {
                    let start = current_inline(&mut stack).map_or(0, |i| i.text.len());
                    style_marks.push((InlineStyle::Strike, start, None));
                }
                Tag::Link { dest_url, .. } => {
                    let start = current_inline(&mut stack).map_or(0, |i| i.text.len());
                    style_marks.push((InlineStyle::Link, start, Some(dest_url.to_string())));
                }
                _ => {}
            },
            Event::End(end) => match end {
                TagEnd::Paragraph => {
                    if let Some(Container::Paragraph(inline)) = stack.pop() {
                        push_block(&mut stack, MdBlock::Paragraph(inline));
                    }
                }
                TagEnd::Heading(_) => {
                    if let Some(Container::Heading(level, inline)) = stack.pop() {
                        push_block(&mut stack, MdBlock::Heading(level, inline));
                    }
                }
                TagEnd::BlockQuote(_) => {
                    if let Some(Container::Quote(blocks)) = stack.pop() {
                        push_block(&mut stack, MdBlock::Quote(blocks));
                    }
                }
                TagEnd::CodeBlock => {
                    if let Some(Container::Code { language, text }) = stack.pop() {
                        push_block(&mut stack, MdBlock::Code { language, text });
                    }
                }
                TagEnd::List(_) => {
                    if let Some(Container::List { start, items }) = stack.pop() {
                        push_block(&mut stack, MdBlock::List { start, items });
                    }
                }
                TagEnd::Item => {
                    if let Some(Container::Item { task, blocks }) = stack.pop()
                        && let Some(Container::List { items, .. }) = stack.last_mut()
                    {
                        items.push((task, blocks));
                    }
                }
                TagEnd::TableHead => {
                    if let Some(Container::Table {
                        head,
                        in_head,
                        current_row,
                        ..
                    }) = stack.last_mut()
                    {
                        *in_head = false;
                        if !current_row.is_empty() {
                            head.append(current_row);
                        }
                    }
                }
                TagEnd::TableRow => {
                    if let Some(Container::Table {
                        head,
                        rows,
                        in_head,
                        current_row,
                        ..
                    }) = stack.last_mut()
                    {
                        let row = std::mem::take(current_row);
                        if *in_head {
                            *head = row;
                        } else {
                            rows.push(row);
                        }
                    }
                }
                TagEnd::TableCell => {
                    if let Some(Container::TableCell(inline)) = stack.pop()
                        && let Some(Container::Table {
                            head,
                            in_head,
                            current_row,
                            ..
                        }) = stack.last_mut()
                    {
                        if *in_head {
                            head.push(inline);
                        } else {
                            current_row.push(inline);
                        }
                    }
                }
                TagEnd::Table => {
                    if let Some(Container::Table {
                        aligns, head, rows, ..
                    }) = stack.pop()
                    {
                        push_block(&mut stack, MdBlock::Table { aligns, head, rows });
                    }
                }
                TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough | TagEnd::Link => {
                    if let Some((style, start, url)) = style_marks.pop()
                        && let Some(inline) = current_inline(&mut stack)
                    {
                        let end = inline.text.len();
                        if start < end {
                            inline.styles.push((start..end, style));
                            if let Some(url) = url {
                                inline.links.push((start..end, url));
                            }
                        }
                    }
                }
                _ => {}
            },
            Event::Text(text) => {
                if let Some(Container::Code { text: buf, .. }) = stack.last_mut() {
                    buf.push_str(&text);
                } else {
                    if current_inline(&mut stack).is_none()
                        && matches!(stack.last(), Some(Container::Item { .. }))
                    {
                        stack.push(Container::Paragraph(InlineRun::default()));
                    }
                    if let Some(inline) = current_inline(&mut stack) {
                        inline.text.push_str(&text);
                    }
                }
            }
            Event::Code(code) => {
                if current_inline(&mut stack).is_none()
                    && matches!(stack.last(), Some(Container::Item { .. }))
                {
                    stack.push(Container::Paragraph(InlineRun::default()));
                }
                if let Some(inline) = current_inline(&mut stack) {
                    let start = inline.text.len();
                    inline.text.push_str(&code);
                    let end = inline.text.len();
                    if start < end {
                        inline.styles.push((start..end, InlineStyle::Code));
                    }
                }
            }
            Event::SoftBreak => {
                if let Some(inline) = current_inline(&mut stack) {
                    inline.text.push(' ');
                }
            }
            Event::HardBreak => {
                if let Some(inline) = current_inline(&mut stack) {
                    inline.text.push('\n');
                }
            }
            Event::Rule => push_block(&mut stack, MdBlock::Rule),
            Event::TaskListMarker(done) => {
                if let Some(Container::Item { task, .. }) = stack.last_mut() {
                    *task = Some(done);
                }
            }
            _ => {}
        }
    }

    // Flush any unclosed streaming block cleanly.
    while stack.len() > 1 {
        match stack.pop() {
            Some(Container::Paragraph(inline)) => {
                push_block(&mut stack, MdBlock::Paragraph(inline));
            }
            Some(Container::Heading(level, inline)) => {
                push_block(&mut stack, MdBlock::Heading(level, inline));
            }
            Some(Container::Code { language, text }) => {
                push_block(&mut stack, MdBlock::Code { language, text });
            }
            Some(Container::Quote(blocks)) => push_block(&mut stack, MdBlock::Quote(blocks)),
            Some(Container::Item { task, blocks }) => {
                if let Some(Container::List { items, .. }) = stack.last_mut() {
                    items.push((task, blocks));
                }
            }
            Some(Container::List { start, items }) => {
                push_block(&mut stack, MdBlock::List { start, items });
            }
            _ => {}
        }
    }

    match stack.pop() {
        Some(Container::Root(blocks)) => blocks,
        _ => Vec::new(),
    }
}

fn open_http_link(link: &str) {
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
}

fn render_inline(
    id: ElementId,
    inline: &InlineRun,
    cursor: &EntryCursor,
    separator: &'static str,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let colors = &theme.colors;
    let rule = theme.underline_thickness();
    let styles: Vec<(Range<usize>, HighlightStyle)> = inline
        .styles
        .iter()
        .map(|(range, style)| {
            let highlight = match style {
                InlineStyle::Strong => HighlightStyle {
                    font_weight: Some(FontWeight::SEMIBOLD),
                    ..Default::default()
                },
                InlineStyle::Emphasis => HighlightStyle {
                    font_style: Some(FontStyle::Italic),
                    ..Default::default()
                },
                InlineStyle::Strike => HighlightStyle {
                    strikethrough: Some(StrikethroughStyle {
                        thickness: rule,
                        color: Some(colors.fg_muted),
                    }),
                    ..Default::default()
                },
                InlineStyle::Code => HighlightStyle {
                    background_color: Some(colors.sunken),
                    color: Some(colors.fg),
                    ..Default::default()
                },
                InlineStyle::Link => HighlightStyle {
                    color: Some(colors.link),
                    underline: Some(UnderlineStyle {
                        thickness: rule,
                        color: Some(colors.link.opacity(0.4)),
                        wavy: false,
                    }),
                    ..Default::default()
                },
            };
            (range.clone(), highlight)
        })
        .collect();
    cursor.interactive_text(
        id,
        inline.text.clone().into(),
        styles,
        inline.links.clone(),
        Rc::new(open_http_link),
        separator,
        cx,
    )
}

fn render_blocks(
    id: &ElementId,
    blocks: &[MdBlock],
    cursor: &EntryCursor,
    separator: &'static str,
    next_id: &mut usize,
    window: &mut Window,
    cx: &mut App,
) -> Vec<AnyElement> {
    let colors = cx.theme().colors.clone();
    let radius_md = cx.theme().radius(Radius::Md);
    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        let ordinal = *next_id;
        *next_id += 1;
        let elem_id: ElementId = (id.clone(), format!("md-{ordinal}")).into();
        let rendered = match block {
            MdBlock::Paragraph(inline) => div()
                .text_color(colors.fg)
                .child(render_inline(elem_id, inline, cursor, separator, cx))
                .into_any_element(),
            MdBlock::Heading(level, inline) => {
                let size = match level {
                    1 => TextSize::Xxl,
                    2 => TextSize::Xl,
                    3 => TextSize::Lg,
                    _ => TextSize::Md,
                };
                let text_size = cx.theme().text_size(size);
                div()
                    .pt_2()
                    .text_size(text_size)
                    .font_weight(if *level <= 2 {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(colors.fg)
                    .child(render_inline(elem_id, inline, cursor, "\n\n", cx))
                    .into_any_element()
            }
            MdBlock::Quote(inner) => div()
                .flex()
                .flex_col()
                .gap_2()
                .pl_4()
                .border_l_2()
                .border_color(colors.border_strong)
                .text_color(colors.fg_muted)
                .children(render_blocks(id, inner, cursor, "\n", next_id, window, cx))
                .into_any_element(),
            MdBlock::Code { language, text } => selectable_code_block(
                elem_id,
                language.clone().map(Into::into),
                text.clone().into(),
                cursor,
                window,
                cx,
            ),
            MdBlock::List { start, items } => {
                let mut list_div = div().flex().flex_col().gap_1();
                for (ix, (task, body)) in items.iter().enumerate() {
                    let marker: AnyElement = match (task, start) {
                        (Some(done), _) => Icon::new(if *done {
                            IconName::SquareCheck
                        } else {
                            IconName::Square
                        })
                        .size(IconSize::Sm)
                        .color(if *done {
                            colors.focus
                        } else {
                            colors.fg_subtle
                        })
                        .into_any_element(),
                        (None, Some(first)) => div()
                            .text_color(colors.fg_muted)
                            .child(format!("{}.", first + ix as u64))
                            .into_any_element(),
                        (None, None) => div()
                            .text_color(colors.fg_muted)
                            .child("•")
                            .into_any_element(),
                    };
                    let item_children = render_blocks(id, body, cursor, "\n", next_id, window, cx);
                    list_div = list_div.child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                div()
                                    .flex_none()
                                    .min_w_5()
                                    .flex()
                                    .justify_end()
                                    .child(marker),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .when(*task == Some(true), |body| {
                                        body.text_color(colors.fg_subtle)
                                    })
                                    .children(item_children),
                            ),
                    );
                }
                list_div.into_any_element()
            }
            MdBlock::Table { aligns, head, rows } => {
                let mut head_row = div().flex().bg(colors.hover);
                for (col, inline) in head.iter().enumerate() {
                    let cell_id: ElementId = (id.clone(), format!("th-{ordinal}-{col}")).into();
                    let sep = if col == 0 { "\n" } else { "\t" };
                    head_row = head_row.child(
                        div()
                            .flex_1()
                            .flex()
                            .px_3()
                            .py_1p5()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(colors.fg_muted)
                            .when(aligns.get(col) == Some(&Alignment::Right), |c| {
                                c.justify_end()
                            })
                            .when(aligns.get(col) == Some(&Alignment::Center), |c| {
                                c.justify_center()
                            })
                            .child(render_inline(cell_id, inline, cursor, sep, cx)),
                    );
                }
                let mut table = div()
                    .flex()
                    .flex_col()
                    .rounded(radius_md)
                    .border_1()
                    .border_color(colors.border)
                    .overflow_hidden()
                    .child(head_row);
                for (r_ix, row) in rows.iter().enumerate() {
                    let mut row_div = div().flex().border_t_1().border_color(colors.border);
                    for (col, inline) in row.iter().enumerate() {
                        let cell_id: ElementId =
                            (id.clone(), format!("td-{ordinal}-{r_ix}-{col}")).into();
                        let sep = if col == 0 { "\n" } else { "\t" };
                        row_div = row_div.child(
                            div()
                                .flex_1()
                                .flex()
                                .px_3()
                                .py_1p5()
                                .when(aligns.get(col) == Some(&Alignment::Right), |c| {
                                    c.justify_end()
                                })
                                .when(aligns.get(col) == Some(&Alignment::Center), |c| {
                                    c.justify_center()
                                })
                                .child(render_inline(cell_id, inline, cursor, sep, cx)),
                        );
                    }
                    table = table.child(row_div);
                }
                table.into_any_element()
            }
            MdBlock::Rule => div()
                .w_full()
                .h(px(1.))
                .my_2()
                .bg(colors.border)
                .into_any_element(),
        };
        out.push(rendered);
    }
    out
}

/// Render Markdown content with full simulated selection support across all blocks.
pub fn selectable_markdown(
    id: impl Into<ElementId>,
    source: &str,
    cursor: &EntryCursor,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let id = id.into();
    let blocks = parse_markdown(source);
    let mut next_id = 0;
    let children = render_blocks(&id, &blocks, cursor, "\n\n", &mut next_id, window, cx);
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_2()
        .text_size(cx.theme().text_size(TextSize::Base))
        .line_height(relative(1.6))
        .children(children)
        .into_any_element()
}
