use super::{transcript::Format, *};
use crate::{
    clipboard::{Clipboard, SystemClipboard},
    run::{ObservationView, SignalGuard, TerminalGuard, terminal_area},
    selection::{SelectionMouseOutcome, ViewportSelection, format_copied_notice},
};
use crossterm::{
    event::{
        DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyModifiers,
        MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
};
use mf_chat::display::{Message as DisplayMessage, PreviewSegment, Text, UserPlacement};
use ratatui::{
    Terminal, TerminalOptions, Viewport,
    backend::CrosstermBackend,
    layout::{Constraint, Layout, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListState, Paragraph, Wrap},
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    io::{IsTerminal, Write},
    time::Instant,
};
use unicode_segmentation::UnicodeSegmentation;

const MAX_EDITOR_BYTES: usize = 256 * 1024;
const MAX_PROMPT_HISTORY: usize = 200;
const LOADING_FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// A role header, optionally followed by a one-cell activity indicator.
///
/// The indicator keeps its single separating space so the header keeps its width
/// when the turn settles and the spinner disappears.
fn role_label(text: &str, color: Color, indicator: Option<char>) -> Line<'static> {
    let mut spans = vec![Span::styled(
        safe(text).replace('\n', "\\n"),
        Style::default().fg(color).add_modifier(Modifier::BOLD),
    )];
    if let Some(frame) = indicator {
        spans.push(Span::styled(
            format!(" {frame}"),
            Style::default().fg(Color::Cyan),
        ));
    }
    Line::from(spans)
}

struct MessageGroup<'a> {
    index: usize,
    message: &'a DisplayMessage,
    results: BTreeMap<&'a str, (&'a Text, usize)>,
}

impl MessageGroup<'_> {
    fn tool_ids(&self) -> impl Iterator<Item = &str> {
        let (calls, standalone) = match self.message {
            DisplayMessage::Assistant { tools, .. } => (tools.as_slice(), None),
            DisplayMessage::ToolResult { id, .. } => (&[][..], Some(id.as_str())),
            _ => (&[][..], None),
        };
        calls.iter().map(|call| call.id.as_str()).chain(standalone)
    }
}

// Pair only visible results in the same assistant batch. A history page can cut
// through a batch, so unmatched calls and results remain independently visible.
fn message_groups<'a>(
    messages: impl Iterator<Item = &'a DisplayMessage>,
) -> impl Iterator<Item = MessageGroup<'a>> {
    let mut messages = messages.enumerate().peekable();
    std::iter::from_fn(move || {
        let (index, message) = messages.next()?;
        let mut results = BTreeMap::new();
        if let DisplayMessage::Assistant { tools, .. } = message {
            let mut pending: BTreeSet<_> = tools.iter().map(|call| call.id.as_str()).collect();
            while let Some((_, DisplayMessage::ToolResult { id, content, bytes })) =
                messages.peek().copied()
                && pending.remove(id.as_str())
            {
                results.insert(id.as_str(), (content, *bytes));
                messages.next();
            }
        }
        Some(MessageGroup {
            index,
            message,
            results,
        })
    })
}

fn group_gap(transcript: &mut super::transcript::Transcript, key: &str) {
    transcript.plain(format!("{key}:gap"), vec![Line::default()]);
}

fn render_tools<'a>(
    transcript: &mut super::transcript::Transcript,
    key: &str,
    tools: impl IntoIterator<Item = ToolGroup<'a>>,
    expanded: &BTreeSet<String>,
    focused: Option<&str>,
) {
    for (index, tool) in tools.into_iter().enumerate() {
        if index > 0 {
            group_gap(transcript, &format!("{key}:call:{index}"));
        }
        tool.render(transcript, expanded, focused);
    }
}

fn render_assistant<'a>(
    transcript: &mut super::transcript::Transcript,
    key: &str,
    text: Option<&Text>,
    tools: impl IntoIterator<Item = ToolGroup<'a>>,
    indicator: Option<char>,
    expanded: &BTreeSet<String>,
    focused: Option<&str>,
) {
    let label_key = format!("{key}:label");
    let mut header = role_label("Assistant", Color::Cyan, indicator);
    if focused == Some(label_key.as_str()) {
        header = header.style(Style::default().add_modifier(Modifier::REVERSED));
    }
    transcript.plain(label_key, vec![header]);
    if let Some(text) = text.filter(|text| !text.is_empty()) {
        transcript.deferred(format!("{key}:body"), text, Format::Markdown);
    }
    render_tools(transcript, key, tools, expanded, focused);
}

fn user_label(placement: UserPlacement) -> &'static str {
    match placement {
        UserPlacement::Prompt => "You",
        UserPlacement::Steering => "You [steering]",
        UserPlacement::Queued => "You [queued]",
    }
}

#[allow(clippy::too_many_arguments)]
fn render_message_group(
    transcript: &mut super::transcript::Transcript,
    key: &str,
    group: &MessageGroup<'_>,
    turn: &str,
    executions: &BTreeMap<String, mf_chat::ToolExecution>,
    subagents: &[mf_chat::AgentRunSummary],
    cache: &history::SubAgentCache,
    expanded: &BTreeSet<String>,
    focused: Option<&str>,
) {
    if group.index > 0 {
        group_gap(transcript, key);
    }
    let (label, content) = match group.message {
        DisplayMessage::User { content, placement } => (user_label(*placement), content),
        DisplayMessage::System(content) => ("System", content),
        DisplayMessage::Assistant { content, tools } => {
            let tools = tools.iter().map(|call| {
                let subagent = subagents
                    .iter()
                    .rev()
                    .find(|run| run.parent_run_id.is_none() && run.parent_tool_call_id == call.id)
                    .map(|summary| ToolSubAgent::Persisted {
                        summary,
                        turn_runs: subagents,
                        cache,
                    });
                ToolGroup {
                    key: tool_key(turn, &call.id),
                    title: tool_call_label(Some(&call.name), &call.id),
                    arguments: Some(&call.arguments),
                    result: group.results.get(call.id.as_str()).copied(),
                    output: None,
                    execution: executions
                        .get(&call.id)
                        .filter(|execution| execution.name == call.name),
                    subagent,
                }
            });
            render_assistant(
                transcript,
                key,
                Some(content),
                tools,
                None,
                expanded,
                focused,
            );
            return;
        }
        DisplayMessage::ToolResult { id, content, bytes } => {
            ToolGroup::standalone_result(turn, id, (content, *bytes), executions.get(id))
                .render(transcript, expanded, focused);
            return;
        }
    };
    let label_key = format!("{key}:label");
    let mut header = role_label(label, Color::Cyan, None);
    if focused == Some(label_key.as_str()) {
        header = header.style(Style::default().add_modifier(Modifier::REVERSED));
    }
    transcript.plain(label_key, vec![header]);
    transcript.deferred(format!("{key}:body"), content, Format::Literal);
}

fn tool_key(turn: &str, id: &str) -> String {
    // A provider ID may contain the same suffix as one of the group's body keys.
    format!("tool:{turn}:{}:{id}", id.len())
}

fn preview_tool_key(turn: &str, model: &str, index: u64) -> String {
    format!("tool-preview:{turn}:{}:{model}:{index}", model.len())
}

fn tool_call_label(name: Option<&str>, reference: &str) -> String {
    match name {
        Some(name) => format!("Tool call {name} [{reference}]"),
        None => format!("Tool call [{reference}]"),
    }
}

fn format_duration_ms(ms: i64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let secs = ms / 1000;
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

fn truncate_inline(text: &str, max_chars: usize) -> String {
    let single = safe(text).replace('\n', " ");
    let trimmed = single.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_owned()
    } else {
        let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn subagent_state_label(state: &str) -> &'static str {
    match state {
        "running" => "Running",
        "succeeded" => "Succeeded",
        "failed" => "Failed",
        "cancelled" => "Cancelled",
        "interrupted" => "Interrupted",
        _ => "Unknown",
    }
}

fn format_subagent_badge(tools: usize, total_tokens: i64, child_runs: usize) -> String {
    let mut parts = Vec::new();
    if tools > 0 {
        parts.push(format!(
            "{tools} {}",
            if tools == 1 { "tool" } else { "tools" }
        ));
    }
    if child_runs > 0 {
        parts.push(format!(
            "{child_runs} {}",
            if child_runs == 1 { "child" } else { "children" }
        ));
    }
    if total_tokens > 0 {
        parts.push(format!("{} tok", format_token_count(total_tokens as u64)));
    }
    if parts.is_empty() {
        "sub-agent".into()
    } else {
        format!("sub-agent ({})", parts.join(" · "))
    }
}

fn format_turn_subagent_footer(runs: &[mf_chat::AgentRunSummary], columns: u16) -> Option<String> {
    if runs.is_empty() {
        return None;
    }
    let summary = mf_chat::SubAgentTurnSummary::from_runs(runs);
    let label = if columns < mf_chat::performance::FULL_FOOTER_COLUMNS {
        "Sub"
    } else {
        "Sub-agents"
    };
    let run_word = if summary.runs == 1 { "run" } else { "runs" };
    if summary.total_tokens > 0 {
        Some(format!(
            "{label}: {} {run_word}, {} tok",
            summary.runs,
            format_token_count(summary.total_tokens as u64)
        ))
    } else {
        Some(format!("{label}: {} {run_word}", summary.runs))
    }
}

const MAX_INLINE_SUBAGENT_DEPTH: usize = 3;

enum ToolSubAgent<'a> {
    Live {
        run: &'a preview::LiveSubAgentRun,
        all_runs: &'a BTreeMap<String, preview::LiveSubAgentRun>,
        order: &'a [String],
    },
    Persisted {
        summary: &'a mf_chat::AgentRunSummary,
        turn_runs: &'a [mf_chat::AgentRunSummary],
        cache: &'a history::SubAgentCache,
    },
}

impl<'a> ToolSubAgent<'a> {
    fn is_terminal(&self) -> bool {
        let state = match self {
            Self::Live { run, .. } => run.state.as_str(),
            Self::Persisted { summary, .. } => summary.state.as_str(),
        };
        state != "running"
    }

    fn status_badge(&self) -> String {
        match self {
            Self::Live { run, .. } => match run.duration_ms {
                Some(ms) => format!(
                    "{} {}",
                    subagent_state_label(&run.state),
                    format_duration_ms(ms)
                ),
                None => subagent_state_label(&run.state).into(),
            },
            Self::Persisted { summary, .. } => match summary.duration_ms {
                Some(ms) => format!(
                    "{} {}",
                    subagent_state_label(&summary.state),
                    format_duration_ms(ms)
                ),
                None => subagent_state_label(&summary.state).into(),
            },
        }
    }

    fn summary_suffix(&self) -> String {
        match self {
            Self::Live { run, all_runs, .. } => {
                let child_runs = all_runs
                    .values()
                    .filter(|c| c.parent_call_path_key.as_deref() == Some(&run.call_path_key))
                    .count();
                format_subagent_badge(run.tool_call_count, run.total_tokens, child_runs)
            }
            Self::Persisted { summary, .. } => format_subagent_badge(
                summary.tool_call_count.max(0) as usize,
                summary.total_tokens,
                summary.child_run_count.max(0) as usize,
            ),
        }
    }

    fn collapsed_live_line(&self) -> Option<Line<'static>> {
        let Self::Live { run, .. } = self else {
            return None;
        };
        if run.state != "running" {
            return None;
        }
        let detail = if let Some(tool) = &run.active_tool_name {
            if let Some(output) = &run.active_tool_output {
                format!("active: {tool} — {}", truncate_inline(output, 60))
            } else {
                format!("active: {tool}")
            }
        } else if !run.active_text.trim().is_empty() {
            truncate_inline(&run.active_text, 76)
        } else {
            return None;
        };
        Some(Line::styled(
            format!("  └─ {detail}"),
            Style::default().fg(Color::DarkGray),
        ))
    }

    fn render_expanded(&self, transcript: &mut super::transcript::Transcript, key: &str) {
        let mut lines = Vec::new();
        match self {
            Self::Live {
                run,
                all_runs,
                order,
            } => {
                lines.push(role_label(
                    &format!(
                        "Sub-agent {} [{}] (Enter/o to inspect)",
                        run.agent_name,
                        self.status_badge()
                    ),
                    Color::Cyan,
                    None,
                ));
                push_live_subagent_lines(&mut lines, run, all_runs, order, "", 1);
            }
            Self::Persisted {
                summary,
                turn_runs,
                cache,
            } => {
                lines.push(role_label(
                    &format!(
                        "Sub-agent {} [{}] (Enter/o to inspect)",
                        summary.agent_name,
                        self.status_badge()
                    ),
                    Color::Cyan,
                    None,
                ));
                push_persisted_subagent_lines(&mut lines, summary, turn_runs, cache, "", 1);
            }
        }
        transcript.plain(format!("{key}:subagent"), lines);
    }
}

const MAX_INLINE_SUBAGENT_MESSAGES: usize = 3;
const MAX_INLINE_MESSAGE_LINES: usize = 4;

fn push_indented_text(lines: &mut Vec<Line<'static>>, prefix: &str, body: &str, style: Style) {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return;
    }
    let mut truncated = false;
    for (rendered, raw_line) in trimmed.lines().enumerate() {
        if rendered >= MAX_INLINE_MESSAGE_LINES {
            truncated = true;
            break;
        }
        lines.push(Line::from(vec![
            Span::styled(format!("{prefix}│ "), Style::default().fg(Color::DarkGray)),
            Span::styled(safe(raw_line), style),
        ]));
    }
    if truncated {
        lines.push(Line::styled(
            format!("{prefix}│ … (Enter/o for full transcript)"),
            Style::default().fg(Color::DarkGray),
        ));
    }
}

fn push_leaf_tool_lines(
    lines: &mut Vec<Line<'static>>,
    prefix: &str,
    name: &str,
    id: &str,
    is_final_tool_call: bool,
    arguments: Option<&str>,
) {
    let suffix = if is_final_tool_call { " (final)" } else { "" };
    lines.push(Line::from(vec![
        Span::styled(format!("{prefix}├─ "), Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!("Tool {} [{}]{suffix}", safe(name), safe(id)),
            Style::default().fg(Color::Yellow),
        ),
    ]));
    if is_final_tool_call && let Some(args) = arguments.map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(Line::from(vec![
            Span::styled(format!("{prefix}│  "), Style::default().fg(Color::DarkGray)),
            Span::styled(truncate_inline(args, 76), Style::default().fg(Color::Gray)),
        ]));
    }
}

fn push_live_subagent_lines(
    lines: &mut Vec<Line<'static>>,
    run: &preview::LiveSubAgentRun,
    all_runs: &BTreeMap<String, preview::LiveSubAgentRun>,
    order: &[String],
    prefix: &str,
    depth: usize,
) {
    let mut completed_tools: BTreeSet<&str> = BTreeSet::new();
    for msg in &run.messages {
        if let mf_chat::ChatMessage::ToolResult { tool_call_id, .. } = msg {
            completed_tools.insert(tool_call_id.as_str());
        }
    }

    let assistant_msgs: Vec<_> = run
        .messages
        .iter()
        .filter_map(|msg| match msg {
            mf_chat::ChatMessage::Assistant {
                content,
                tool_calls,
                ..
            } => Some((content.as_str(), tool_calls.as_deref().unwrap_or_default())),
            _ => None,
        })
        .collect();
    let skipped = assistant_msgs
        .len()
        .saturating_sub(MAX_INLINE_SUBAGENT_MESSAGES);
    if skipped > 0 {
        lines.push(Line::styled(
            format!(
                "{prefix}│ … {skipped} earlier {} (Enter/o for full transcript)",
                if skipped == 1 { "message" } else { "messages" }
            ),
            Style::default().fg(Color::DarkGray),
        ));
    }

    let mut had_block = false;
    let visible = &assistant_msgs[skipped..];
    for (idx, (content, tool_calls)) in visible.iter().enumerate() {
        let is_last_assistant = idx + 1 == visible.len();
        if had_block {
            lines.push(Line::styled(
                format!("{prefix}│"),
                Style::default().fg(Color::DarkGray),
            ));
        }
        had_block = true;
        if !content.trim().is_empty() {
            lines.push(Line::from(vec![
                Span::styled(format!("{prefix}│ "), Style::default().fg(Color::DarkGray)),
                Span::styled(
                    "Assistant",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
            push_indented_text(lines, prefix, content, Style::default());
        }
        for call in *tool_calls {
            let child = (depth < MAX_INLINE_SUBAGENT_DEPTH)
                .then(|| {
                    order.iter().rev().find_map(|child_key| {
                        let candidate = all_runs.get(child_key)?;
                        (candidate.parent_call_path_key.as_deref() == Some(&run.call_path_key)
                            && candidate.parent_tool_call_id == call.id)
                            .then_some(candidate)
                    })
                })
                .flatten();
            if let Some(child) = child {
                let child_runs = all_runs
                    .values()
                    .filter(|c| c.parent_call_path_key.as_deref() == Some(&child.call_path_key))
                    .count();
                let badge =
                    format_subagent_badge(child.tool_call_count, child.total_tokens, child_runs);
                let status = match child.duration_ms {
                    Some(ms) => format!(
                        "{} {}",
                        subagent_state_label(&child.state),
                        format_duration_ms(ms)
                    ),
                    None => subagent_state_label(&child.state).into(),
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("{prefix}├─ "), Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        format!("[{status}] {} · {badge}", safe(&child.agent_name)),
                        Style::default().fg(Color::Cyan),
                    ),
                ]));
                push_live_subagent_lines(
                    lines,
                    child,
                    all_runs,
                    order,
                    &format!("{prefix}│  "),
                    depth + 1,
                );
            } else {
                let is_final = is_last_assistant
                    && run.state == "succeeded"
                    && !completed_tools.contains(call.id.as_str());
                let args = is_final
                    .then(|| serde_json::to_string(&call.arguments).ok())
                    .flatten();
                push_leaf_tool_lines(
                    lines,
                    prefix,
                    &call.name,
                    &call.id,
                    is_final,
                    args.as_deref(),
                );
            }
        }
    }
    if !run.active_text.trim().is_empty() {
        if had_block {
            lines.push(Line::styled(
                format!("{prefix}│"),
                Style::default().fg(Color::DarkGray),
            ));
        }
        lines.push(Line::from(vec![
            Span::styled(format!("{prefix}│ "), Style::default().fg(Color::DarkGray)),
            Span::styled(
                "Assistant (streaming)",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
        push_indented_text(lines, prefix, &run.active_text, Style::default());
    }
    if let Some(tool) = &run.active_tool_name {
        let suffix = run
            .active_tool_output
            .as_deref()
            .map(|out| format!(" — {}", truncate_inline(out, 60)))
            .unwrap_or_default();
        lines.push(Line::styled(
            format!("{prefix}├─ Active tool: {}{suffix}", safe(tool)),
            Style::default().fg(Color::Yellow),
        ));
    }
    if let Some(error) = &run.error {
        lines.push(Line::styled(
            format!("{prefix}├─ Error: {}", truncate_inline(error, 84)),
            Style::default().fg(Color::Red),
        ));
    }
    let mut meta = Vec::new();
    if let Some(model) = &run.model {
        meta.push(safe(model));
    }
    if run.total_tokens > 0 {
        meta.push(format!(
            "{} in / {} out ({} tok)",
            format_token_count(run.input_tokens.max(0) as u64),
            format_token_count(run.output_tokens.max(0) as u64),
            format_token_count(run.total_tokens.max(0) as u64),
        ));
    }
    if let Some(ms) = run.duration_ms {
        meta.push(format_duration_ms(ms));
    }
    if !meta.is_empty() {
        lines.push(Line::styled(
            format!("{prefix}└─ {}", meta.join(" · ")),
            Style::default().fg(Color::DarkGray),
        ));
    }
}

fn push_persisted_subagent_lines(
    lines: &mut Vec<Line<'static>>,
    summary: &mf_chat::AgentRunSummary,
    turn_runs: &[mf_chat::AgentRunSummary],
    cache: &history::SubAgentCache,
    prefix: &str,
    depth: usize,
) {
    if let Some(page) = cache.get(&summary.id) {
        let mut completed_tools: BTreeSet<&str> = BTreeSet::new();
        for record in &page.messages {
            if let DisplayMessage::ToolResult { id, .. } = &record.message {
                completed_tools.insert(id.as_str());
            }
        }
        let assistant_msgs: Vec<_> = page
            .messages
            .iter()
            .filter_map(|record| match &record.message {
                DisplayMessage::Assistant { content, tools } => Some((content, tools.as_slice())),
                _ => None,
            })
            .collect();
        let skipped = assistant_msgs
            .len()
            .saturating_sub(MAX_INLINE_SUBAGENT_MESSAGES);
        if skipped > 0 {
            lines.push(Line::styled(
                format!(
                    "{prefix}│ … {skipped} earlier {} (Enter/o for full transcript)",
                    if skipped == 1 { "message" } else { "messages" }
                ),
                Style::default().fg(Color::DarkGray),
            ));
        }
        let mut had_block = false;
        let visible = &assistant_msgs[skipped..];
        for (idx, (content, tools)) in visible.iter().enumerate() {
            let is_last_assistant = idx + 1 == visible.len();
            if had_block {
                lines.push(Line::styled(
                    format!("{prefix}│"),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            had_block = true;
            if let Ok(body) = content.load()
                && !body.trim().is_empty()
            {
                lines.push(Line::from(vec![
                    Span::styled(format!("{prefix}│ "), Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        "Assistant",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]));
                push_indented_text(lines, prefix, &body, Style::default());
            }
            for call in *tools {
                let child = (depth < MAX_INLINE_SUBAGENT_DEPTH)
                    .then(|| {
                        turn_runs.iter().rev().find(|c| {
                            c.parent_run_id.as_deref() == Some(&summary.id)
                                && c.parent_tool_call_id == call.id
                        })
                    })
                    .flatten();
                if let Some(child) = child {
                    let badge = format_subagent_badge(
                        child.tool_call_count.max(0) as usize,
                        child.total_tokens,
                        child.child_run_count.max(0) as usize,
                    );
                    let status = match child.duration_ms {
                        Some(ms) => format!(
                            "{} {}",
                            subagent_state_label(&child.state),
                            format_duration_ms(ms)
                        ),
                        None => subagent_state_label(&child.state).into(),
                    };
                    lines.push(Line::from(vec![
                        Span::styled(format!("{prefix}├─ "), Style::default().fg(Color::DarkGray)),
                        Span::styled(
                            format!("[{status}] {} · {badge}", safe(&child.agent_name)),
                            Style::default().fg(Color::Cyan),
                        ),
                    ]));
                    push_persisted_subagent_lines(
                        lines,
                        child,
                        turn_runs,
                        cache,
                        &format!("{prefix}│  "),
                        depth + 1,
                    );
                } else {
                    let is_final = is_last_assistant
                        && summary.state == "succeeded"
                        && !completed_tools.contains(call.id.as_str());
                    let args = is_final.then(|| call.arguments.load().ok()).flatten();
                    push_leaf_tool_lines(
                        lines,
                        prefix,
                        &call.name,
                        &call.id,
                        is_final,
                        args.as_deref(),
                    );
                }
            }
        }
        for draft in &page.unfinished {
            if let Ok(body) = draft.text.load()
                && !body.trim().is_empty()
            {
                let label = draft
                    .output
                    .as_ref()
                    .map(|o| format!("Output {}: ", safe(&o.name)))
                    .or_else(|| {
                        draft
                            .tool
                            .as_ref()
                            .and_then(|t| t.name.as_deref())
                            .map(|name| format!("Tool {}: ", safe(name)))
                    })
                    .unwrap_or_else(|| "Unfinished: ".into());
                lines.push(Line::styled(
                    format!("{prefix}├─ {label}{}", truncate_inline(&body, 76)),
                    Style::default().fg(Color::Yellow),
                ));
            }
        }
    } else if let Some(error) = cache.error(&summary.id) {
        lines.push(Line::styled(
            format!(
                "{prefix}├─ Could not load transcript: {}",
                truncate_inline(error, 72)
            ),
            Style::default().fg(Color::Yellow),
        ));
    } else if cache.is_loading(&summary.id) || summary.message_count > 0 {
        lines.push(Line::styled(
            format!("{prefix}├─ Loading sub-agent transcript..."),
            Style::default().fg(Color::DarkGray),
        ));
    }
    if let Some(error) = &summary.error {
        lines.push(Line::styled(
            format!("{prefix}├─ Error: {}", truncate_inline(error, 84)),
            Style::default().fg(Color::Red),
        ));
    }
    let mut meta = Vec::new();
    if let Some(model) = &summary.model {
        meta.push(safe(model));
    }
    if summary.total_tokens > 0 {
        meta.push(format!(
            "{} in / {} out ({} tok)",
            format_token_count(summary.input_tokens.max(0) as u64),
            format_token_count(summary.output_tokens.max(0) as u64),
            format_token_count(summary.total_tokens.max(0) as u64),
        ));
    }
    if let Some(ms) = summary.duration_ms {
        meta.push(format_duration_ms(ms));
    }
    if !meta.is_empty() {
        lines.push(Line::styled(
            format!("{prefix}└─ {}", meta.join(" · ")),
            Style::default().fg(Color::DarkGray),
        ));
    }
}

struct ToolGroup<'a> {
    key: String,
    title: String,
    arguments: Option<&'a Text>,
    result: Option<(&'a Text, usize)>,
    output: Option<&'a Text>,
    execution: Option<&'a mf_chat::ToolExecution>,
    subagent: Option<ToolSubAgent<'a>>,
}

impl<'a> ToolGroup<'a> {
    fn standalone_result(
        turn: &str,
        id: &str,
        content: (&'a Text, usize),
        execution: Option<&'a mf_chat::ToolExecution>,
    ) -> Self {
        Self {
            key: tool_key(turn, id),
            title: format!("Tool result [{id}] ({} bytes)", content.1),
            arguments: None,
            result: Some(content),
            output: None,
            execution,
            subagent: None,
        }
    }

    fn render(
        self,
        transcript: &mut super::transcript::Transcript,
        expanded: &BTreeSet<String>,
        focused: Option<&str>,
    ) {
        let Self {
            key,
            title,
            arguments,
            result,
            output,
            execution,
            subagent,
        } = self;
        let open = expanded.contains(&key);
        let marker = if open { "[-]" } else { "[+]" };
        let status = match (&subagent, execution) {
            (Some(sub), Some(exec))
                if sub.is_terminal()
                    && matches!(
                        exec.phase,
                        Some(
                            mf_chat::ToolExecutionPhase::Running
                                | mf_chat::ToolExecutionPhase::Failed
                                | mf_chat::ToolExecutionPhase::Interrupted
                        )
                    ) =>
            {
                Some(tool_status_with_duration(exec))
            }
            (Some(sub), _) => Some(sub.status_badge()),
            (None, Some(exec)) => Some(tool_status_with_duration(exec)),
            (None, None) => None,
        };
        let suffix = subagent
            .as_ref()
            .map(|sub| format!(" · {}", sub.summary_suffix()))
            .unwrap_or_default();
        let label = if let Some(status) = status {
            format!("{marker} [{status}] {title}{suffix}")
        } else {
            format!("{marker} {title}{suffix}")
        };
        let mut header = role_label(&label, Color::Yellow, None);
        if focused == Some(key.as_str()) {
            header = header.style(Style::default().add_modifier(Modifier::REVERSED));
        }
        transcript.plain(key.clone(), vec![header]);
        if !open {
            if let Some(line) = subagent
                .as_ref()
                .and_then(ToolSubAgent::collapsed_live_line)
            {
                transcript.plain(format!("{key}:subagent:live"), vec![line]);
            }
            return;
        }
        if let Some(arguments) = arguments {
            transcript.deferred(format!("{key}:arguments"), arguments, Format::Json);
        }
        if let Some(subagent) = &subagent {
            subagent.render_expanded(transcript, &key);
        }
        if let Some(output) = output {
            transcript.plain(
                format!("{key}:output:label"),
                vec![role_label("Command output (latest)", Color::Yellow, None)],
            );
            transcript.deferred(format!("{key}:output"), output, Format::Literal);
        }
        if let Some((content, bytes)) = result {
            if arguments.is_some() || subagent.is_some() {
                transcript.plain(
                    format!("{key}:result:label"),
                    vec![role_label(
                        &format!("Tool result ({bytes} bytes)"),
                        Color::Yellow,
                        None,
                    )],
                );
            }
            transcript.deferred(format!("{key}:result"), content, Format::Literal);
        } else if arguments.is_none() && output.is_none() && subagent.is_none() {
            transcript.plain(
                format!("{key}:arguments"),
                vec![Line::styled(
                    "No argument preview",
                    Style::default().fg(Color::DarkGray),
                )],
            );
        }
    }
}

fn unique_preview_ids(segments: &[Arc<PreviewSegment>]) -> BTreeSet<&str> {
    let mut unique = BTreeSet::new();
    let mut repeated = BTreeSet::new();
    for id in segments
        .iter()
        .filter_map(|segment| segment.tool.as_ref()?.id.as_deref())
    {
        if !unique.insert(id) {
            repeated.insert(id);
        }
    }
    unique.retain(|id| !repeated.contains(id));
    unique
}

struct LiveMessage<'a> {
    model_call_id: &'a str,
    text: Option<&'a Text>,
    tools: Vec<ToolGroup<'a>>,
}

struct LiveMessages<'a> {
    messages: Vec<LiveMessage<'a>>,
    unmatched: Vec<ToolGroup<'a>>,
}

fn live_messages<'a>(
    turn: &str,
    segments: &'a [Arc<PreviewSegment>],
    executions: &'a BTreeMap<String, mf_chat::ToolExecution>,
    live_subagents: &'a BTreeMap<String, preview::LiveSubAgentRun>,
    live_subagent_order: &'a [String],
    persisted_subagents: &'a [mf_chat::AgentRunSummary],
    subagent_cache: &'a history::SubAgentCache,
) -> LiveMessages<'a> {
    let unique = unique_preview_ids(segments);
    let outputs: BTreeMap<_, _> = segments
        .iter()
        .filter_map(|s| {
            let t = s.output.as_ref()?;
            Some(((s.model_call_id.as_str(), t.tool_call_id.as_str()), &s.text))
        })
        .collect();
    let arguments: BTreeSet<_> = segments
        .iter()
        .filter_map(|s| {
            let id = s
                .tool
                .as_ref()?
                .id
                .as_deref()
                .filter(|id| unique.contains(id))?;
            Some((s.model_call_id.as_str(), id))
        })
        .collect();
    let output_ids: BTreeSet<_> = outputs.keys().map(|(_, id)| *id).collect();
    let find_subagent = |tool_id: Option<&str>| -> Option<ToolSubAgent<'a>> {
        let id = tool_id?;
        if let Some(run) = live_subagent_order.iter().rev().find_map(|key| {
            live_subagents
                .get(key)
                .filter(|run| run.parent_call_path_key.is_none() && run.parent_tool_call_id == id)
        }) {
            return Some(ToolSubAgent::Live {
                run,
                all_runs: live_subagents,
                order: live_subagent_order,
            });
        }
        persisted_subagents
            .iter()
            .rev()
            .find(|run| run.parent_run_id.is_none() && run.parent_tool_call_id == id)
            .map(|summary| ToolSubAgent::Persisted {
                summary,
                turn_runs: persisted_subagents,
                cache: subagent_cache,
            })
    };
    let mut messages = Vec::new();
    let mut positions = BTreeMap::new();
    for segment in segments {
        // Preserve first appearance even when segments from different calls are interleaved.
        let model_call_id = segment.model_call_id.as_str();
        let position = *positions.entry(model_call_id).or_insert_with(|| {
            let position = messages.len();
            messages.push(LiveMessage {
                model_call_id,
                text: None,
                tools: Vec::new(),
            });
            position
        });
        let message = &mut messages[position];
        if let Some(output) = &segment.output {
            let id = output.tool_call_id.as_str();
            if !arguments.contains(&(model_call_id, id)) {
                message.tools.push(ToolGroup {
                    key: tool_key(turn, id),
                    title: tool_call_label(Some(&output.name), id),
                    arguments: None,
                    result: None,
                    output: Some(&segment.text),
                    execution: executions.get(id).filter(|e| e.name == output.name),
                    subagent: find_subagent(Some(id)),
                });
            }
            continue;
        }
        let Some(tool) = &segment.tool else {
            message.text = Some(&segment.text);
            continue;
        };
        let id = tool.id.as_deref().filter(|id| unique.contains(id));
        let execution = id.and_then(|id| executions.get(id)).filter(|execution| {
            tool.name
                .as_ref()
                .is_none_or(|name| name == &execution.name)
        });
        let name = tool
            .name
            .as_deref()
            .or_else(|| execution.map(|execution| execution.name.as_str()));
        let index = format!("index {}", tool.index);
        message.tools.push(ToolGroup {
            key: id.map_or_else(
                || preview_tool_key(turn, model_call_id, tool.index),
                |id| tool_key(turn, id),
            ),
            title: tool_call_label(name, id.unwrap_or(&index)),
            arguments: (!segment.text.is_empty()).then_some(&segment.text),
            output: id.and_then(|id| outputs.get(&(model_call_id, id)).copied()),
            result: None,
            execution,
            subagent: find_subagent(id),
        });
    }
    let mut unmatched: Vec<ToolGroup<'a>> = executions
        .iter()
        .filter(|(id, _)| !unique.contains(id.as_str()) && !output_ids.contains(id.as_str()))
        .map(|(id, execution)| ToolGroup {
            key: tool_key(turn, id),
            title: tool_call_label(Some(&execution.name), id),
            arguments: None,
            result: None,
            output: None,
            execution: Some(execution),
            subagent: find_subagent(Some(id.as_str())),
        })
        .collect();
    // Surface any top-level live sub-agent whose parent tool call had no argument/output delta.
    let mut unmatched_subagent_ids = BTreeSet::new();
    for key in live_subagent_order.iter().rev() {
        let Some(run) = live_subagents.get(key) else {
            continue;
        };
        if run.parent_call_path_key.is_some() {
            continue;
        }
        let id = run.parent_tool_call_id.as_str();
        if unique.contains(id)
            || output_ids.contains(id)
            || executions.contains_key(id)
            || !unmatched_subagent_ids.insert(id)
        {
            continue;
        }
        unmatched.push(ToolGroup {
            key: tool_key(turn, id),
            title: tool_call_label(Some(&run.agent_name), id),
            arguments: None,
            result: None,
            output: None,
            execution: None,
            subagent: Some(ToolSubAgent::Live {
                run,
                all_runs: live_subagents,
                order: live_subagent_order,
            }),
        });
    }
    LiveMessages {
        messages,
        unmatched,
    }
}

fn tool_status(execution: &mf_chat::ToolExecution) -> &'static str {
    use mf_chat::ToolExecutionPhase;
    match execution.phase {
        Some(ToolExecutionPhase::Running) => "Running",
        Some(ToolExecutionPhase::Succeeded) => "Succeeded",
        Some(ToolExecutionPhase::Failed) => "Failed",
        Some(ToolExecutionPhase::Interrupted) => "Interrupted",
        None => "Unknown",
    }
}

fn tool_status_with_duration(execution: &mf_chat::ToolExecution) -> String {
    tool_status(execution).to_owned()
}

fn execution_areas(body: Rect) -> (Rect, Rect) {
    if body.width >= 120 && body.height >= 12 {
        let [chat, panel] =
            Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)])
                .areas(body);
        (chat, panel)
    } else if body.height >= 18 {
        let [chat, panel] = Layout::vertical([
            Constraint::Min(10),
            Constraint::Length((body.height / 3).clamp(8, 14)),
        ])
        .areas(body);
        (chat, panel)
    } else {
        let [chat, panel] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(body);
        (chat, panel)
    }
}

pub fn run_chat(path: &Path, options: ChatOptions) -> Result<u8, ChatRunError> {
    let launch = ChatLaunch::prepare(path, options)?;
    let description = launch.runner.description().clone();
    let controller = ChatController::open(launch)?;
    match run_chat_with_controller(&description, controller, true)? {
        RemoteChatOutcome::Detach(code) => Ok(code),
        RemoteChatOutcome::SwitchFlow => Ok(0),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteChatOutcome {
    Detach(u8),
    SwitchFlow,
}

/// Connect the chat TUI to a local embedded or remote `mf` chat server.
pub fn run_remote_chat(
    config: crate::remote::RemoteConfig,
    server: mf_protocol::ServerInfo,
    mode: crate::remote::AttachMode,
    initial_session: Option<String>,
) -> Result<u8, ChatRunError> {
    let description: mf_telemetry::description::WorkflowDescription =
        serde_json::from_value(server.description.clone()).map_err(|error| {
            ChatRunError::Remote {
                message: format!("invalid workflow description: {error}"),
            }
        })?;
    let controller = ChatController::connect(config, &server, mode, initial_session)?;
    let enable_local_images = mode == crate::remote::AttachMode::LocalEmbedded;
    match run_chat_with_controller(&description, controller, enable_local_images)? {
        RemoteChatOutcome::Detach(code) => Ok(code),
        RemoteChatOutcome::SwitchFlow => Ok(0),
    }
}

/// Connect the chat TUI to a specific chat flow hosted on a multi-flow `mf` server.
pub fn run_remote_chat_flow(
    config: crate::remote::RemoteConfig,
    flow: &mf_protocol::flows::FlowInfo,
    mode: crate::remote::AttachMode,
    initial_session: Option<String>,
) -> Result<RemoteChatOutcome, ChatRunError> {
    let server = crate::remote::client::flow_to_server_info(flow);
    let description: mf_telemetry::description::WorkflowDescription =
        serde_json::from_value(server.description.clone()).map_err(|error| {
            ChatRunError::Remote {
                message: format!("invalid workflow description: {error}"),
            }
        })?;
    let controller =
        ChatController::connect_flow(config, &server, mode, initial_session, flow.name.clone())?;
    let enable_local_images = mode == crate::remote::AttachMode::LocalEmbedded;
    run_chat_with_controller(&description, controller, enable_local_images)
}

fn run_chat_with_controller(
    description: &mf_telemetry::description::WorkflowDescription,
    controller: ChatController,
    enable_local_images: bool,
) -> Result<RemoteChatOutcome, ChatRunError> {
    ensure!(
        io::stdin().is_terminal() && io::stderr().is_terminal(),
        TerminalRequiredSnafu
    );
    let area = terminal_area().context(IoSnafu {
        operation: "read terminal size",
    })?;
    let mut view = ChatView::new(description)?;
    view.apply_controller_state(&controller);
    let signal = SignalGuard::register().context(IoSnafu {
        operation: "register interrupt handler",
    })?;
    let guard = TerminalGuard::enter().context(IoSnafu {
        operation: "enter terminal",
    })?;
    if enable_local_images {
        view.transcript
            .borrow_mut()
            .enable_images(
                std::env::current_dir().context(IoSnafu {
                    operation: "resolve image base directory",
                })?,
                crate::images::terminal_picker(),
            )
            .context(IoSnafu {
                operation: "start image worker",
            })?;
    }
    let mut terminal = Terminal::with_options(
        CrosstermBackend::new(Box::new(io::stderr()) as Box<dyn Write>),
        TerminalOptions {
            viewport: Viewport::Fixed(area),
        },
    )
    .context(IoSnafu {
        operation: "initialize terminal",
    })?;
    let result = (|| {
        execute!(io::stderr(), EnableBracketedPaste).context(IoSnafu {
            operation: "enable paste",
        })?;
        let mut input = crate::input::InputBatcher::default();
        let mut events = Vec::new();
        loop {
            for _ in 0..16 {
                let Some(event) = controller.try_event() else {
                    break;
                };
                view.event(event, &controller);
            }
            if signal.interrupted.swap(false, Ordering::Relaxed) {
                if controller.is_remote_attach() && !view.running && !controller.busy() {
                    break;
                }
                controller.cancel();
            }
            view.draw(&mut terminal, &controller)?;
            input
                .poll_batch(
                    view.inspector.frame_wait(Duration::from_millis(50)),
                    || signal.interrupted.load(Ordering::Relaxed),
                    &mut events,
                )
                .context(IoSnafu {
                    operation: "read terminal",
                })?;
            if view
                .handle_terminal_events(&mut events, &mut terminal, &controller)
                .context(IoSnafu {
                    operation: "resize terminal",
                })?
                || view.switch_flow_requested
            {
                break;
            }
        }
        Ok::<(), ChatRunError>(())
    })();
    *terminal.backend_mut() = CrosstermBackend::new(Box::new(io::sink()));
    let cleanup = controller.close();
    view.transcript.borrow_mut().clear_images();
    let image_cleanup = view.transcript.borrow_mut().flush_images(&mut io::stderr());
    let _ = execute!(io::stderr(), DisableBracketedPaste);
    drop(terminal);
    drop(guard);
    cleanup?;
    image_cleanup.context(IoSnafu {
        operation: "release terminal images",
    })?;
    result?;
    if view.switch_flow_requested {
        Ok(RemoteChatOutcome::SwitchFlow)
    } else {
        Ok(RemoteChatOutcome::Detach(0))
    }
}
fn safe(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            if c.is_control() && c != '\n' {
                c.escape_default().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
}

#[derive(Default)]
struct Editor {
    text: String,
    cursor: usize,
    revision: u64,
}
impl Editor {
    fn insert(&mut self, text: &str) {
        if self.text.len().saturating_add(text.len()) > MAX_EDITOR_BYTES {
            return;
        }
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
        self.revision = self.revision.wrapping_add(1);
    }
    fn previous(&self) -> usize {
        self.text[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index)
    }
    fn next(&self) -> usize {
        self.text[self.cursor..]
            .chars()
            .next()
            .map_or(self.cursor, |c| self.cursor + c.len_utf8())
    }
    fn key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Left => self.cursor = self.previous(),
            KeyCode::Right => self.cursor = self.next(),
            KeyCode::Home => {
                self.cursor = self.text[..self.cursor]
                    .rfind('\n')
                    .map_or(0, |index| index + 1)
            }
            KeyCode::End => {
                self.cursor += self.text[self.cursor..]
                    .find('\n')
                    .unwrap_or(self.text.len() - self.cursor)
            }
            KeyCode::Backspace if self.cursor > 0 => {
                let previous = self.previous();
                self.text.replace_range(previous..self.cursor, "");
                self.cursor = previous;
                self.revision = self.revision.wrapping_add(1);
            }
            KeyCode::Delete if self.cursor < self.text.len() => {
                self.text.replace_range(self.cursor..self.next(), "");
                self.revision = self.revision.wrapping_add(1);
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.insert(&c.to_string())
            }
            _ => {}
        }
    }
    fn set_text(&mut self, text: String, cursor: usize) {
        self.text = text;
        self.cursor = self.text.floor_char_boundary(cursor.min(self.text.len()));
        self.revision = self.revision.wrapping_add(1);
    }
    fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.revision = self.revision.wrapping_add(1);
    }
    fn move_up(&mut self) -> bool {
        let Some(prev_newline) = self.text[..self.cursor].rfind('\n') else {
            return false;
        };
        let col = self.text[prev_newline + 1..self.cursor].chars().count();
        let prev_line_start = self.text[..prev_newline].rfind('\n').map_or(0, |i| i + 1);
        let offset = self.text[prev_line_start..prev_newline]
            .char_indices()
            .nth(col)
            .map_or(prev_newline - prev_line_start, |(i, _)| i);
        self.cursor = prev_line_start + offset;
        true
    }
    fn move_down(&mut self) -> bool {
        let Some(rel_newline) = self.text[self.cursor..].find('\n') else {
            return false;
        };
        let line_end = self.cursor + rel_newline;
        let line_start = self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
        let col = self.text[line_start..self.cursor].chars().count();
        let next_line_start = line_end + 1;
        let next_line_end = self.text[next_line_start..]
            .find('\n')
            .map_or(self.text.len(), |i| next_line_start + i);
        let offset = self.text[next_line_start..next_line_end]
            .char_indices()
            .nth(col)
            .map_or(next_line_end - next_line_start, |(i, _)| i);
        self.cursor = next_line_start + offset;
        true
    }
    fn display(&self, editing: bool) -> String {
        if !editing {
            return safe(&self.text);
        }
        format!(
            "{}▏{}",
            safe(&self.text[..self.cursor]),
            safe(&self.text[self.cursor..])
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Input,
    Browse,
    Commands,
    Sessions,
    Models,
    Schedules,
    Inspect,
    SubAgent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SubAgentFocus {
    Persisted {
        run_id: String,
        turn_id: String,
        label: String,
    },
    Live {
        call_path_key: String,
        label: String,
    },
}

impl SubAgentFocus {
    fn label(&self) -> &str {
        match self {
            Self::Persisted { label, .. } | Self::Live { label, .. } => label,
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    New,
    Switch,
    SwitchFlow,
    Schedules,
    SelectModel,
    CopyLastReply,
    Retry,
    Save,
    Discard,
    Inspect,
    Latest,
    ToggleExecution,
    Reload,
    Quit,
}

enum SlashCommand {
    Reload,
    Flows,
    Schedules,
    Invalid(&'static str),
}

fn parse_slash_command(input: &str) -> Option<SlashCommand> {
    let trimmed = input.trim();
    if trimmed.contains('\n') {
        return None;
    }
    if trimmed == "/reload" {
        return Some(SlashCommand::Reload);
    }
    if trimmed
        .strip_prefix("/reload")
        .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace))
    {
        return Some(SlashCommand::Invalid("/reload does not take arguments"));
    }
    if trimmed == "/flows" {
        return Some(SlashCommand::Flows);
    }
    if trimmed
        .strip_prefix("/flows")
        .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace))
    {
        return Some(SlashCommand::Invalid("/flows does not take arguments"));
    }
    if trimmed == "/schedules" {
        return Some(SlashCommand::Schedules);
    }
    if trimmed
        .strip_prefix("/schedules")
        .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace))
    {
        return Some(SlashCommand::Invalid("/schedules does not take arguments"));
    }
    None
}

enum CopySource {
    Text(Text),
    Owned(String),
}

impl CopySource {
    fn load(&self) -> Result<String, mf_chat::ChatError> {
        match self {
            Self::Text(text) => text.load(),
            Self::Owned(text) => Ok(text.clone()),
        }
    }
}

struct CopyTarget {
    label_key: String,
    role: &'static str,
    is_assistant: bool,
    source: CopySource,
}

fn push_message_group_copy_target(
    targets: &mut Vec<CopyTarget>,
    key: &str,
    message: &DisplayMessage,
) {
    match message {
        DisplayMessage::User { content, placement } if !content.is_empty() => {
            targets.push(CopyTarget {
                label_key: format!("{key}:label"),
                role: user_label(*placement),
                is_assistant: false,
                source: CopySource::Text(content.clone()),
            });
        }
        DisplayMessage::System(content) if !content.is_empty() => {
            targets.push(CopyTarget {
                label_key: format!("{key}:label"),
                role: "System",
                is_assistant: false,
                source: CopySource::Text(content.clone()),
            });
        }
        DisplayMessage::Assistant { content, .. } if !content.is_empty() => {
            targets.push(CopyTarget {
                label_key: format!("{key}:label"),
                role: "Assistant",
                is_assistant: true,
                source: CopySource::Text(content.clone()),
            });
        }
        _ => {}
    }
}

fn tool_copy_source_from_group(
    group: &MessageGroup<'_>,
    scope: &str,
    key: &str,
) -> Option<(&'static str, CopySource)> {
    match group.message {
        DisplayMessage::Assistant { tools, .. } => {
            let call = tools.iter().find(|call| tool_key(scope, &call.id) == key)?;
            if let Some((content, _)) = group.results.get(call.id.as_str()) {
                Some(("Tool result", CopySource::Text((*content).clone())))
            } else {
                Some(("Tool arguments", CopySource::Text(call.arguments.clone())))
            }
        }
        DisplayMessage::ToolResult { id, content, .. } if tool_key(scope, id) == key => {
            Some(("Tool result", CopySource::Text(content.clone())))
        }
        _ => None,
    }
}

fn tool_copy_source_from_live(
    tool: &ToolGroup<'_>,
    key: &str,
) -> Option<(&'static str, CopySource)> {
    if tool.key != key {
        return None;
    }
    if let Some((content, _)) = tool.result {
        Some(("Tool result", CopySource::Text(content.clone())))
    } else if let Some(output) = tool.output {
        Some(("Tool output", CopySource::Text(output.clone())))
    } else {
        tool.arguments
            .map(|args| ("Tool arguments", CopySource::Text(args.clone())))
    }
}

fn next_focus_index(targets: &[CopyTarget], current: Option<&str>, previous: bool) -> usize {
    match current.and_then(|key| targets.iter().position(|target| target.label_key == key)) {
        Some(index) if previous => (index + targets.len() - 1) % targets.len(),
        Some(index) => (index + 1) % targets.len(),
        None => targets.len() - 1,
    }
}

fn compaction_label(status: display::CompactionStatus) -> String {
    match status {
        display::CompactionStatus::Checkpoint {
            tokens_before: Some(tokens),
        } => {
            format!(
                "context compacted from {} tokens",
                format_token_count(tokens)
            )
        }
        display::CompactionStatus::Checkpoint {
            tokens_before: None,
        } => "context compacted".into(),
        display::CompactionStatus::Attempted => "compaction attempted; no checkpoint saved".into(),
        display::CompactionStatus::Failed => "compaction failed".into(),
    }
}

fn committed_notice(result: &mf_chat::ConversationResult) -> String {
    if result.status == "failed" {
        "Failed result saved; model context unchanged".into()
    } else if let Some(status) = result.compaction_status() {
        format!("Saved; {}", compaction_label(status))
    } else if matches!(result.update, mf_chat::MessageUpdate::ReplaceContext { .. }) {
        "Saved; model context replaced".into()
    } else {
        "Saved".into()
    }
}

struct PresentedResult {
    messages: Vec<DisplayMessage>,
    usages: Vec<mf_chat::CallUsage>,
    status: Option<String>,
}

impl PresentedResult {
    fn status(result: &mf_chat::ConversationResult, saved: bool) -> Option<String> {
        if result.status == "failed" {
            Some(
                if saved {
                    "[failed] Model context unchanged"
                } else {
                    "[failed] [not saved] Model context unchanged"
                }
                .into(),
            )
        } else if !saved {
            Some(
                if matches!(result.update, mf_chat::MessageUpdate::ReplaceContext { .. }) {
                    "[not saved] Model context replacement pending"
                } else {
                    "[not saved] Model context update pending"
                }
                .into(),
            )
        } else if let Some(status) = result.compaction_status() {
            Some(format!("[{}]", compaction_label(status)))
        } else if matches!(result.update, mf_chat::MessageUpdate::ReplaceContext { .. }) {
            Some("[model context replaced]".into())
        } else {
            None
        }
    }
}

enum Admission {
    Editor(u64),
    Queued(Invocation),
    Retry,
}

#[derive(Clone, Copy)]
enum InputQueue {
    NextTurn,
    Steering,
}

#[derive(Default)]
struct PendingInputs {
    steering: Vec<Arc<str>>,
    next: Vec<Arc<str>>,
}

impl PendingInputs {
    fn height(&self, available: u16) -> u16 {
        let count = self.steering.len() + self.next.len();
        if count == 0 {
            return 0;
        }
        // A full queue must not take the entire transcript viewport away from a running turn.
        (count + 2).min(usize::from(available / 2)) as u16
    }

    fn render(&self, frame: &mut ratatui::Frame, area: Rect) {
        if area.height == 0 || area.width <= 2 {
            return;
        }
        let area = Rect::new(area.x + 1, area.y, area.width - 2, area.height);
        let height = usize::from(area.height);
        let count = self.steering.len() + self.next.len();
        let spacer = height >= count + 2;
        let hint = height > 1;
        let slots = height - usize::from(spacer) - usize::from(hint);
        // Keep both destinations visible when a tall FIFO has to be clipped.
        let steering = self
            .steering
            .len()
            .min(slots - usize::from(slots > 1 && !self.next.is_empty()));
        let mut rows = Vec::with_capacity(height);
        if spacer {
            rows.push(Line::default());
        }
        for (prefix, entries, limit) in [
            ("Steering: ", &self.steering, steering),
            ("Follow-up: ", &self.next, slots - steering),
        ] {
            rows.extend(
                entries
                    .iter()
                    .take(limit)
                    .map(|text| Line::from(pending_line(prefix, text, area.width))),
            );
        }
        if hint {
            let keys = if self.next.is_empty() {
                "Alt+Down to edit last steering"
            } else if self.steering.is_empty() {
                "Alt+Up to edit last follow-up"
            } else {
                "Alt+Down/Alt+Up to edit last steering/follow-up"
            };
            let prefix = if count > slots {
                format!("↳ +{} more · ", count - slots)
            } else {
                "↳ ".into()
            };
            rows.push(Line::from(pending_line(&prefix, keys, area.width)));
        }
        frame.render_widget(
            Paragraph::new(rows).style(Style::default().add_modifier(Modifier::DIM)),
            area,
        );
    }
}

// Clip the first line in terminal cells without copying the rest of a potentially large prompt.
fn pending_line(prefix: &str, text: &str, width: u16) -> String {
    let width = usize::from(width);
    let mut line = String::new();
    let mut cells = 0;
    let mut before_ellipsis = 0;
    for grapheme in prefix.graphemes(true).chain(text.graphemes(true)) {
        if grapheme.contains('\n') {
            break;
        }
        let escaped;
        let literal = if grapheme.chars().any(char::is_control) {
            escaped = crate::markdown::safe(grapheme);
            &escaped
        } else {
            grapheme
        };
        cells += Span::raw(literal).width();
        if cells > width {
            line.truncate(before_ellipsis);
            line.push_str(&"..."[..width.min(3)]);
            break;
        }
        line.push_str(literal);
        if cells <= width.saturating_sub(3) {
            before_ellipsis = line.len();
        }
    }
    line
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PopupLayout {
    mode: Mode,
    area: Rect,
    list: Rect,
    offset: usize,
    rows: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct MouseLayout {
    editor: Rect,
    popup: Option<PopupLayout>,
}

struct ActivePrompt {
    invocation: Invocation,
    text: String,
    placement: UserPlacement,
}

struct PromptHistoryEntry {
    source: CopySource,
    cached: Option<String>,
}

impl PromptHistoryEntry {
    fn from_text(text: Text) -> Self {
        Self {
            source: CopySource::Text(text),
            cached: None,
        }
    }

    fn from_owned(text: String) -> Self {
        Self {
            source: CopySource::Owned(text),
            cached: None,
        }
    }

    fn load(&mut self) -> Result<&str, mf_chat::ChatError> {
        if self.cached.is_none() {
            self.cached = Some(self.source.load()?);
        }
        Ok(self.cached.as_deref().unwrap_or_default())
    }
}

struct PromptHistoryNav {
    entries: Vec<PromptHistoryEntry>,
    index: usize,
    draft_text: String,
    draft_cursor: usize,
    pristine: bool,
}

fn load_prompt_entry(entry: &mut PromptHistoryEntry, notice: &mut String) -> Option<String> {
    match entry.load() {
        Ok(text) => Some(text.to_owned()),
        Err(error) => {
            *notice = error.to_string();
            None
        }
    }
}

fn tool_confirmation_bar_content(
    req: &mf_protocol::chat::ToolConfirmationDto,
    total_pending: usize,
) -> (String, Color, Vec<Line<'static>>) {
    let is_high = matches!(req.decision.as_str(), "deny" | "review_error")
        || matches!(req.risk_level.as_str(), "high" | "critical");
    let border_color = if is_high { Color::Red } else { Color::Yellow };
    let risk_color = match req.risk_level.as_str() {
        "critical" | "high" => Color::Red,
        "medium" => Color::Yellow,
        _ => Color::Green,
    };
    let decision_color = match req.decision.as_str() {
        "deny" | "review_error" => Color::Red,
        "ask_user" => Color::Yellow,
        _ => Color::Green,
    };
    let override_tag = match req.decision.as_str() {
        "deny" => " [OVERRIDE DENY]",
        "review_error" => " [REVIEWER ERROR]",
        _ => "",
    };
    let title = if total_pending > 1 {
        format!(" Tool confirmation (1/{total_pending}){override_tag} ")
    } else {
        format!(" Tool confirmation{override_tag} ")
    };

    let args_compact = serde_json::to_string(&req.arguments).unwrap_or_else(|_| "{}".into());
    let max_args_chars = 160usize;
    let args_preview = if args_compact.chars().count() > max_args_chars {
        let prefix: String = args_compact.chars().take(max_args_chars).collect();
        let remaining = args_compact.chars().count() - max_args_chars;
        format!("{prefix}... (+{remaining} chars)")
    } else {
        args_compact
    };

    let lines: Vec<Line<'static>> = vec![
        Line::from(vec![
            Span::styled("Tool: ", Style::default().add_modifier(Modifier::BOLD)),
            Span::styled(
                safe(&req.tool_name).replace('\n', " "),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" ({})", safe(&req.tool_call_id).replace('\n', " ")),
                Style::default().add_modifier(Modifier::DIM),
            ),
            Span::raw("  |  "),
            Span::styled("Reviewer: ", Style::default().add_modifier(Modifier::BOLD)),
            Span::styled(
                safe(&req.decision).replace('\n', " "),
                Style::default()
                    .fg(decision_color)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  |  "),
            Span::styled("Risk: ", Style::default().add_modifier(Modifier::BOLD)),
            Span::styled(
                safe(&req.risk_level).replace('\n', " "),
                Style::default().fg(risk_color).add_modifier(Modifier::BOLD),
            ),
            Span::raw("  |  "),
            Span::styled("Auth: ", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(safe(&req.user_authorization).replace('\n', " ")),
        ]),
        Line::from(vec![
            Span::styled("Rationale: ", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(safe(&req.rationale).replace('\n', " ")),
        ]),
        Line::from(vec![
            Span::styled("Args: ", Style::default().add_modifier(Modifier::BOLD)),
            Span::styled(
                safe(&args_preview).replace('\n', " "),
                Style::default().fg(Color::Gray),
            ),
        ]),
    ];

    (title, border_color, lines)
}

fn tool_confirmation_bar_height(
    req: &mf_protocol::chat::ToolConfirmationDto,
    total_pending: usize,
    width: u16,
    max_height: u16,
) -> u16 {
    if width < 20 || max_height < 3 {
        return 0;
    }
    let (_, _, lines) = tool_confirmation_bar_content(req, total_pending);
    let content_rows = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .line_count(width)
        .min(u16::MAX as usize) as u16;
    content_rows.saturating_add(1).min(max_height).min(7)
}

fn render_tool_confirmation_bar(
    frame: &mut ratatui::Frame,
    area: Rect,
    req: &mf_protocol::chat::ToolConfirmationDto,
    total_pending: usize,
) -> bool {
    if area.width < 20 || area.height < 3 {
        return false;
    }
    let (title, border_color, lines) = tool_confirmation_bar_content(req, total_pending);
    let block = Block::default()
        .borders(Borders::TOP)
        .border_style(Style::default().fg(border_color))
        .title(Span::styled(
            title,
            Style::default()
                .fg(border_color)
                .add_modifier(Modifier::BOLD),
        ));
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false }),
        area,
    );
    true
}

struct ChatView {
    session: Option<Session>,
    history: history::History,
    subagent_cache: history::SubAgentCache,
    subagent_stack: Vec<SubAgentFocus>,
    subagent_expanded: BTreeSet<String>,
    subagent_focused: Option<String>,
    subagent_focused_message: Option<String>,
    subagent_scroll: Cell<usize>,
    subagent_transcript: RefCell<super::transcript::Transcript>,
    editor: Editor,
    drafts: BTreeMap<String, Editor>,
    session_prompts: Vec<(String, Vec<String>)>,
    recent_prompts: Vec<String>,
    history_nav: Option<PromptHistoryNav>,
    mode: Mode,
    selected: usize,
    sessions: Option<SessionPage>,
    sessions_after: Option<String>,
    confirm_delete_session: Option<String>,
    supports_model_selection: bool,
    supports_steering: bool,
    active_model: Option<String>,
    active_context_window: Option<u64>,
    context_tokens: Option<u64>,
    loading_default_model: bool,
    models: Option<Vec<mf_chat::ModelInfo>>,
    models_error: Option<String>,
    model_filter: String,
    pending: Option<Admission>,
    /// The turn being presented until its authoritative messages reload.
    active: Option<ActivePrompt>,
    /// Whether that turn is still executing, separate from what is presented.
    running: bool,
    compacting: bool,
    retained: bool,
    reply: Option<PresentedResult>,
    preview: LivePreview,
    expanded_tools: BTreeSet<String>,
    focused_tool: Option<String>,
    focused_message: Option<String>,
    clipboard: Box<dyn Clipboard>,
    latest_invocation: Option<Invocation>,
    observation: Option<LocalObservation>,
    show_execution: bool,
    inspector: ObservationView,
    scroll: Cell<usize>,
    mouse_layout: Cell<MouseLayout>,
    transcript: RefCell<super::transcript::Transcript>,
    notice: String,
    outcome: String,
    animation_started: Instant,
    remote_badge: Option<(String, crate::remote::ConnectionState)>,
    pending_initial_session: Option<String>,
    can_switch_flow: bool,
    switch_flow_requested: bool,
    schedules: Vec<mf_protocol::schedules::ScheduleInfo>,
    schedules_notice: Option<String>,
    confirm_delete_schedule: Option<String>,
    pending_confirmations: Vec<mf_protocol::chat::ToolConfirmationDto>,
    visible_confirmation_id: RefCell<Option<String>>,
    schedules_selection: RefCell<ViewportSelection>,
}
fn format_token_count(tokens: u64) -> String {
    if tokens >= 10_000 {
        format!("{:.1}k", tokens as f64 / 1000.0)
    } else {
        tokens.to_string()
    }
}

fn format_context_window(tokens: u64) -> String {
    if tokens < 1_000 {
        tokens.to_string()
    } else if tokens < 10_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else if tokens < 1_000_000 {
        format!("{}k", (tokens as f64 / 1_000.0).round() as u64)
    } else if tokens < 10_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else {
        format!("{}M", (tokens as f64 / 1_000_000.0).round() as u64)
    }
}

fn format_context_usage(tokens: Option<u64>, window: u64) -> (String, Color) {
    let window_label = format_context_window(window);
    match tokens {
        Some(used) => {
            let percent = (used as f64 / window as f64) * 100.0;
            let color = if percent >= 90.0 {
                Color::Red
            } else if percent >= 70.0 {
                Color::Yellow
            } else {
                Color::DarkGray
            };
            (format!("{percent:.1}%/{window_label}"), color)
        }
        None => (format!("?/{window_label}"), Color::DarkGray),
    }
}

fn append_diagnostic(output: &mut String, diagnostic: &str) {
    let mut seen: BTreeSet<String> = output.lines().map(str::to_owned).collect();
    for line in diagnostic
        .trim()
        .lines()
        .filter(|line| !line.trim().is_empty())
    {
        if seen.insert(line.to_owned()) {
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(line);
        }
    }
}

impl ChatView {
    fn new(
        description: &mf_telemetry::description::WorkflowDescription,
    ) -> Result<Self, ChatRunError> {
        Ok(Self {
            session: None,
            history: history::History::default(),
            subagent_cache: history::SubAgentCache::default(),
            subagent_stack: Vec::new(),
            subagent_expanded: BTreeSet::new(),
            subagent_focused: None,
            subagent_focused_message: None,
            subagent_scroll: Cell::new(0),
            subagent_transcript: RefCell::default(),
            editor: Editor::default(),
            drafts: BTreeMap::new(),
            session_prompts: Vec::new(),
            recent_prompts: Vec::new(),
            history_nav: None,
            mode: Mode::Input,
            selected: 0,
            sessions: None,
            sessions_after: None,
            confirm_delete_session: None,
            supports_model_selection: false,
            supports_steering: false,
            active_model: None,
            active_context_window: None,
            context_tokens: Some(0),
            loading_default_model: false,
            models: None,
            models_error: None,
            model_filter: String::new(),
            pending: None,
            active: None,
            running: false,
            compacting: false,
            retained: false,
            reply: None,
            preview: LivePreview::default(),
            expanded_tools: BTreeSet::new(),
            focused_tool: None,
            focused_message: None,
            clipboard: Box::new(SystemClipboard),
            latest_invocation: None,
            observation: None,
            show_execution: true,
            inspector: ObservationView::new(description)?,
            scroll: Cell::new(0),
            mouse_layout: Cell::default(),
            transcript: RefCell::default(),
            notice: "Start a conversation, or Ctrl+S to resume one".into(),
            outcome: String::new(),
            animation_started: Instant::now(),
            remote_badge: None,
            pending_initial_session: None,
            can_switch_flow: false,
            switch_flow_requested: false,
            schedules: Vec::new(),
            schedules_notice: None,
            confirm_delete_schedule: None,
            pending_confirmations: Vec::new(),
            visible_confirmation_id: RefCell::new(None),
            schedules_selection: RefCell::default(),
        })
    }
    fn apply_controller_state(&mut self, controller: &ChatController) {
        self.supports_model_selection = controller.supports_model_selection();
        self.supports_steering = controller.supports_steering();
        self.active_model = controller.initial_model().map(str::to_owned);
        self.active_context_window = controller.initial_context_window();
        self.loading_default_model = controller.loading_default_model();
        self.remote_badge = controller.remote_badge();
        self.pending_initial_session = controller.initial_session_id().map(str::to_owned);
        self.can_switch_flow = controller.flow_name().is_some();
    }
    fn send(&mut self, controller: &ChatController, command: ChatCommand) -> bool {
        match controller.send(command) {
            Ok(()) => true,
            Err(error) => {
                self.notice = error.to_string();
                false
            }
        }
    }
    fn load_latest(&mut self, controller: &ChatController) {
        if let Some(session) = &self.session {
            self.send(
                controller,
                ChatCommand::Load {
                    session_id: session.id.clone(),
                    before: None,
                },
            );
        }
    }
    fn switch(&mut self, session: Option<Session>) {
        let old = self
            .session
            .as_ref()
            .map(|s| s.id.clone())
            .unwrap_or_default();
        self.drafts.insert(old, std::mem::take(&mut self.editor));
        let new = session.as_ref().map(|s| s.id.clone()).unwrap_or_default();
        self.editor = self.drafts.remove(&new).unwrap_or_default();
        self.session_prompts.clear();
        self.history_nav = None;
        self.session = session;
        self.pending_initial_session = None;
        self.context_tokens = self.session.is_none().then_some(0);
        self.transcript.get_mut().clear();
        self.subagent_transcript.get_mut().clear();
        self.mouse_layout.set(MouseLayout::default());
        self.history.clear();
        self.subagent_cache.clear();
        self.subagent_stack.clear();
        self.pending_confirmations.clear();
        self.subagent_expanded.clear();
        self.subagent_focused = None;
        self.subagent_focused_message = None;
        self.subagent_scroll.set(0);
        self.active = None;
        self.running = false;
        self.compacting = false;
        self.preview = LivePreview::default();
        self.expanded_tools.clear();
        self.focused_tool = None;
        self.focused_message = None;
        self.reply = None;
        self.retained = false;
        self.latest_invocation = None;
        self.observation = None;
        self.scroll.set(0);
        self.outcome.clear();
        self.notice.clear();
        self.confirm_delete_session = None;
        self.mode = Mode::Input;
    }
    fn clear_active_session_for_delete(&mut self) {
        self.editor = self.drafts.remove("").unwrap_or_default();
        self.session_prompts.clear();
        self.history_nav = None;
        self.session = None;
        self.pending_initial_session = None;
        self.context_tokens = Some(0);
        self.transcript.get_mut().clear();
        self.subagent_transcript.get_mut().clear();
        self.mouse_layout.set(MouseLayout::default());
        self.history.clear();
        self.subagent_cache.clear();
        self.subagent_stack.clear();
        self.pending_confirmations.clear();
        self.subagent_expanded.clear();
        self.subagent_focused = None;
        self.subagent_focused_message = None;
        self.subagent_scroll.set(0);
        self.pending = None;
        self.active = None;
        self.running = false;
        self.compacting = false;
        self.preview = LivePreview::default();
        self.expanded_tools.clear();
        self.focused_tool = None;
        self.focused_message = None;
        self.reply = None;
        self.retained = false;
        self.latest_invocation = None;
        self.observation = None;
        self.scroll.set(0);
        self.outcome.clear();
        if matches!(self.mode, Mode::SubAgent | Mode::Inspect | Mode::Browse) {
            self.mode = Mode::Input;
        }
    }
    fn event(&mut self, event: ChatEvent, controller: &ChatController) {
        let selected_action = (self.mode == Mode::Commands)
            .then(|| self.actions().get(self.selected).map(|(action, _)| *action))
            .flatten();
        match event {
            ChatEvent::Sessions(page) => {
                self.sessions = Some(page);
                self.confirm_delete_session = None;
                self.selected = 0;
            }
            ChatEvent::SessionDeleted { id, notice } => {
                if self.confirm_delete_session.as_deref() == Some(id.as_str()) {
                    self.confirm_delete_session = None;
                }
                self.drafts.remove(&id);
                if self.pending_initial_session.as_deref() == Some(id.as_str()) {
                    self.pending_initial_session = None;
                }
                let deleted_active = self.session.as_ref().is_some_and(|s| s.id == id);
                let active_title = deleted_active
                    .then(|| self.session.as_ref().map(|s| s.title.clone()))
                    .flatten();
                if deleted_active {
                    self.clear_active_session_for_delete();
                }
                let mut removed_title = None;
                let mut removed_from_page = false;
                let mut need_refresh = false;
                if let Some(page) = &mut self.sessions {
                    if let Some(pos) = page.sessions.iter().position(|s| s.id == id) {
                        removed_title = Some(page.sessions.remove(pos).title);
                        removed_from_page = true;
                    }
                    if page.next_after.as_deref() == Some(id.as_str()) {
                        if let Some(last) = page.sessions.last() {
                            page.next_after = Some(last.id.clone());
                        } else {
                            page.next_after = None;
                            need_refresh = true;
                        }
                    }
                }
                if self.sessions_after.as_deref() == Some(id.as_str()) {
                    self.sessions_after = None;
                }
                if removed_from_page && self.mode == Mode::Sessions {
                    let count = self.session_rows().len();
                    self.selected = self.selected.min(count.saturating_sub(1));
                }
                if need_refresh && self.mode == Mode::Sessions {
                    let after = self.sessions_after.clone();
                    self.sessions = None;
                    self.send(controller, ChatCommand::ListSessions { after });
                }
                if let Some(msg) = notice {
                    if let Some(title) = removed_title.or(active_title) {
                        self.notice =
                            format!("Deleted chat \"{}\"", safe(&title).replace('\n', " "));
                    } else {
                        self.notice = msg;
                    }
                } else if deleted_active {
                    self.notice = "Current chat was deleted".into();
                }
            }
            ChatEvent::Models(result) => match result {
                Ok(models) => {
                    if let Some(current) = self.active_model.as_deref()
                        && let Some(found) = models.iter().find(|model| model.id == current)
                    {
                        self.active_context_window = found
                            .context_window
                            .and_then(|value| u64::try_from(value).ok())
                            .filter(|&value| value > 0);
                    }
                    self.models_error = None;
                    self.models = Some(models);
                    let filtered = self.filtered_models();
                    self.selected = self
                        .active_model
                        .as_deref()
                        .and_then(|current| filtered.iter().position(|model| model.id == current))
                        .unwrap_or(0);
                }
                Err(error) => {
                    self.models = None;
                    self.models_error = Some(error);
                    self.selected = 0;
                }
            },
            ChatEvent::Schedules(result) => match result {
                Ok(mut schedules) => {
                    crate::remote::schedules_ui::sort_schedules(&mut schedules);
                    self.schedules = schedules;
                    self.schedules_notice = None;
                    if self.mode == Mode::Schedules {
                        if self.schedules.is_empty() {
                            self.selected = 0;
                        } else {
                            self.selected = self.selected.min(self.schedules.len() - 1);
                        }
                    }
                }
                Err(error) => {
                    self.schedules_notice = Some(format!("Schedule load failed: {error}"));
                }
            },
            ChatEvent::ScheduleUpserted { schedule, notice } => {
                crate::remote::schedules_ui::upsert_schedule(&mut self.schedules, *schedule);
                if let Some(msg) = notice {
                    self.schedules_notice = Some(msg.clone());
                    self.notice = msg;
                }
                if self.mode == Mode::Schedules && !self.schedules.is_empty() {
                    self.selected = self.selected.min(self.schedules.len() - 1);
                }
            }
            ChatEvent::ScheduleDeleted { id, notice } => {
                if self.confirm_delete_schedule.as_deref() == Some(id.as_str()) {
                    self.confirm_delete_schedule = None;
                }
                crate::remote::schedules_ui::remove_schedule(&mut self.schedules, &id);
                if let Some(msg) = notice {
                    self.schedules_notice = Some(msg.clone());
                    self.notice = msg;
                }
                if self.mode == Mode::Schedules {
                    if self.schedules.is_empty() {
                        self.selected = 0;
                    } else {
                        self.selected = self.selected.min(self.schedules.len() - 1);
                    }
                }
            }
            ChatEvent::ScheduleNotice(msg) => {
                self.schedules_notice = Some(msg.clone());
                self.notice = msg;
            }
            ChatEvent::ModelSelected {
                model,
                context_window,
                automatic,
                warning,
            } => {
                self.loading_default_model = false;
                self.active_model = model.clone();
                self.active_context_window = context_window.filter(|&value| value > 0);
                if let Some(warning) = warning {
                    if let Some(model) = &model {
                        self.notice = format!(
                            "Model set to {} (preferences not saved: {})",
                            safe(model).replace('\n', " "),
                            safe(&warning).replace('\n', " ")
                        );
                    }
                } else if !automatic && let Some(model) = &model {
                    self.notice = format!("Model set to {}", safe(model).replace('\n', " "));
                }
            }
            ChatEvent::ContextWindow {
                model,
                context_window,
            } => {
                if self.active_model.as_deref() == Some(model.as_str()) {
                    self.active_context_window = context_window.filter(|&value| value > 0);
                }
            }
            ChatEvent::Loaded {
                session,
                page,
                context_tokens,
            } => {
                let matches_initial =
                    self.pending_initial_session.as_deref() == Some(session.id.as_str());
                if self.session.as_ref().is_some_and(|s| s.id == session.id) || matches_initial {
                    if matches_initial {
                        self.pending_initial_session = None;
                        self.notice.clear();
                    }
                    // Keep presenting the in-flight turn until the page that carries it
                    // arrives, so previews and authoritative messages swap in one frame.
                    let settled = !self.running
                        && !self.retained
                        && self.latest_invocation.as_ref().is_some_and(|invocation| {
                            page.messages.iter().any(|record| {
                                record.turn_id == invocation.turn_id
                                    && record.turn_state != "running"
                            })
                        });
                    self.session = Some(session);
                    self.history.insert(page);
                    self.prune_settled_session_prompts();
                    self.context_tokens = context_tokens;
                    if settled {
                        self.active = None;
                        self.preview = LivePreview::default();
                        self.reply = None;
                    }
                }
            }
            ChatEvent::Submitted {
                session,
                invocation,
                prompt,
            } => {
                let admission = self.pending.take();
                let placement = UserPlacement::admitted(matches!(&admission,
                    Some(Admission::Queued(claimed)) if claimed == &invocation));
                if let Some(Admission::Editor(revision)) = admission
                    && revision == self.editor.revision
                {
                    self.editor = Editor::default();
                    self.history_nav = None;
                }
                self.record_recent_prompt(&prompt);
                self.record_turn_prompt(&invocation.turn_id, prompt.clone());
                self.transcript.get_mut().clear_images();
                self.session = Some(session);
                self.latest_invocation = Some(invocation.clone());
                self.preview = LivePreview::default();
                self.reply = None;
                self.active = Some(ActivePrompt {
                    invocation,
                    text: prompt,
                    placement,
                });
                self.running = true;
                self.compacting = false;
                self.observation = None;
                self.retained = false;
                self.outcome.clear();
                self.notice.clear();
            }
            ChatEvent::Preview {
                invocation,
                preview,
            } => {
                if self.running
                    && self
                        .active
                        .as_ref()
                        .is_some_and(|active| active.invocation == invocation)
                {
                    self.replace_preview(preview);
                }
            }
            ChatEvent::Compacting { invocation, active } => {
                if self.running
                    && self
                        .active
                        .as_ref()
                        .is_some_and(|current| current.invocation == invocation)
                {
                    self.compacting = active;
                }
            }
            ChatEvent::ToolConfirmations(confirmations) => {
                if let Some(first) = confirmations.first() {
                    self.notice = format!(
                        "Confirmation required for `{}` ({}, risk={}): y approve, n/Esc deny",
                        safe(&first.tool_name),
                        safe(&first.decision),
                        safe(&first.risk_level),
                    );
                }
                self.pending_confirmations = confirmations;
            }
            ChatEvent::NextTurnClaimed { invocation, .. }
            | ChatEvent::RemoteTurnClaimed { invocation } => {
                self.pending = Some(Admission::Queued(invocation))
            }
            ChatEvent::Connection(state) => {
                if let Some((label, _)) = &self.remote_badge {
                    self.remote_badge = Some((label.clone(), state));
                }
            }
            ChatEvent::UnsentNextTurns {
                session_id,
                prompts,
            } => {
                if self
                    .session
                    .as_ref()
                    .is_some_and(|session| session.id == session_id)
                {
                    self.restore_input(prompts);
                }
            }
            ChatEvent::UnsentSteering {
                invocation,
                prompts,
            } => {
                if self
                    .active
                    .as_ref()
                    .is_some_and(|active| active.invocation == invocation)
                {
                    self.restore_input(prompts);
                }
            }
            ChatEvent::Observing(observation) => self.observation = Some(observation),
            ChatEvent::Finished {
                invocation,
                resolution,
                stderr,
                capture_error,
                ..
            } => {
                if self
                    .latest_invocation
                    .as_ref()
                    .is_some_and(|latest| latest != &invocation)
                {
                    return;
                }
                self.transcript.get_mut().clear_images();
                self.preview.incomplete = true;
                self.pending_confirmations.clear();
                if self.running {
                    let canonical = format!("tool:{}:", invocation.turn_id);
                    let anonymous = format!("tool-preview:{}:", invocation.turn_id);
                    self.expanded_tools
                        .retain(|key| !key.starts_with(&canonical) && !key.starts_with(&anonymous));
                }
                self.running = false;
                self.compacting = false;
                let handing_off = matches!(self.pending, Some(Admission::Queued(_)));
                if !handing_off {
                    self.pending = None;
                }
                self.retained = false;
                self.reply = None;
                self.latest_invocation = Some(invocation);
                match resolution {
                    Ok(resolution) => {
                        let mut details: Vec<_> = resolution
                            .diagnostics
                            .iter()
                            .map(ToString::to_string)
                            .collect();
                        match resolution.state {
                            CompletionState::Committed(completion) => {
                                if completion.result.status != "failed" {
                                    if matches!(
                                        completion.result.update,
                                        mf_chat::MessageUpdate::ReplaceContext { .. }
                                    ) {
                                        self.context_tokens = None;
                                    } else if let Some(tokens) =
                                        mf_chat::context_tokens(&completion.result.usages)
                                    {
                                        self.context_tokens = Some(tokens);
                                    }
                                }
                                self.notice = committed_notice(&completion.result);
                                if let Some(error) = &completion.result.error {
                                    details.push(error.clone());
                                }
                                let reply = match controller.display_reply(
                                    &completion.invocation,
                                    completion.result.display_messages().len(),
                                ) {
                                    Some(Ok(messages)) => Some(messages),
                                    Some(Err(error)) => {
                                        details.push(error.to_string());
                                        None
                                    }
                                    None => None,
                                };
                                self.present_result(completion.result, true, reply);
                            }
                            CompletionState::Uncommitted(pending) => {
                                self.retained = true;
                                self.notice =
                                    "Result not saved. Ctrl+P to save or discard it".into();
                                if let Some(error) = &pending.completion.result.error {
                                    details.push(error.clone());
                                }
                                self.present_result(pending.completion.result, false, None);
                            }
                            CompletionState::Finished(turn) => {
                                self.notice = format!("Turn {}. Ctrl+P for recovery", turn.state);
                                if let Some(error) = turn.error {
                                    details.push(error);
                                }
                            }
                            CompletionState::NotBegun => {
                                self.active = None;
                                self.notice = "Turn did not start".into();
                            }
                        }
                        self.outcome.clear();
                        for detail in details {
                            append_diagnostic(&mut self.outcome, &detail);
                        }
                    }
                    Err(error) => {
                        self.active = None;
                        self.retained = true;
                        self.notice = "Result needs recovery. Ctrl+P to save or discard it".into();
                        self.outcome.clear();
                        append_diagnostic(&mut self.outcome, &error.to_string());
                    }
                }
                if let Some(error) = capture_error {
                    append_diagnostic(&mut self.outcome, &error);
                }
                if !stderr.is_empty() {
                    append_diagnostic(&mut self.outcome, &stderr);
                }
                if !handing_off {
                    self.load_latest(controller);
                }
            }
            ChatEvent::RemoteFinished {
                invocation,
                phase,
                detail,
                notice,
                diagnostics,
                result,
                saved,
                retained,
                stderr,
                capture_error,
            } => {
                if self
                    .latest_invocation
                    .as_ref()
                    .is_some_and(|latest| latest != &invocation)
                {
                    return;
                }
                self.transcript.get_mut().clear_images();
                self.preview.incomplete = true;
                self.pending_confirmations.clear();
                if self.running {
                    let canonical = format!("tool:{}:", invocation.turn_id);
                    let anonymous = format!("tool-preview:{}:", invocation.turn_id);
                    self.expanded_tools
                        .retain(|key| !key.starts_with(&canonical) && !key.starts_with(&anonymous));
                }
                self.running = false;
                self.compacting = false;
                let handing_off = matches!(self.pending, Some(Admission::Queued(_)));
                if !handing_off {
                    self.pending = None;
                }
                self.retained = retained;
                self.reply = None;
                self.latest_invocation = Some(invocation);
                self.outcome.clear();
                if let Some(result) = result {
                    if saved && result.status != "failed" {
                        if matches!(result.update, mf_chat::MessageUpdate::ReplaceContext { .. }) {
                            self.context_tokens = None;
                        } else if let Some(tokens) = mf_chat::context_tokens(&result.usages) {
                            self.context_tokens = Some(tokens);
                        }
                    }
                    self.notice = notice.unwrap_or_else(|| {
                        if saved {
                            committed_notice(&result)
                        } else {
                            "Result not saved. Ctrl+P to save or discard it".into()
                        }
                    });
                    self.present_result(result, saved, None);
                } else {
                    self.notice = notice.unwrap_or_else(|| match phase {
                        mf_protocol::chat::SessionPhase::Succeeded => "Saved".into(),
                        mf_protocol::chat::SessionPhase::Unsaved => {
                            "Result not saved. Ctrl+P to save or discard it".into()
                        }
                        mf_protocol::chat::SessionPhase::Cancelled
                        | mf_protocol::chat::SessionPhase::Stopping => {
                            "Turn cancelled. Ctrl+P for recovery".into()
                        }
                        _ => "Turn failed. Ctrl+P for recovery".into(),
                    });
                }
                if diagnostics.is_empty() {
                    if let Some(detail) = detail {
                        append_diagnostic(&mut self.outcome, &detail);
                    }
                } else {
                    for line in diagnostics {
                        append_diagnostic(&mut self.outcome, &line);
                    }
                }
                if let Some(error) = capture_error {
                    append_diagnostic(&mut self.outcome, &error);
                }
                if !stderr.is_empty() {
                    append_diagnostic(&mut self.outcome, &stderr);
                }
                if !handing_off {
                    self.load_latest(controller);
                }
            }
            ChatEvent::Error { admission, source } => {
                let detail = source.to_string();
                if admission {
                    self.pending = None;
                    let was_running = std::mem::take(&mut self.running);
                    if let Some(prompt) = self.active.take()
                        && was_running
                        && self.editor.text.is_empty()
                    {
                        self.editor.insert(&prompt.text);
                        self.history_nav = None;
                    }
                    self.outcome.clear();
                    append_diagnostic(&mut self.outcome, &detail);
                    self.load_latest(controller);
                }
                self.notice = detail;
            }
            ChatEvent::Reloaded {
                description,
                supports_steering,
                supports_model_selection,
                model,
                context_window,
                loading_default_model,
                workflow_name,
                warning,
            } => {
                match ObservationView::new(&description) {
                    Ok(inspector) => self.inspector = inspector,
                    Err(error) => {
                        self.notice = error.to_string();
                        return;
                    }
                }
                self.observation = None;
                if self.mode == Mode::Inspect {
                    self.mode = Mode::Input;
                }
                self.supports_steering = supports_steering;
                self.supports_model_selection = supports_model_selection;
                self.active_model = model;
                self.active_context_window = context_window.filter(|&value| value > 0);
                self.loading_default_model = loading_default_model;
                self.models = None;
                self.models_error = None;
                self.model_filter.clear();
                if self.mode == Mode::Models {
                    self.mode = Mode::Input;
                }
                let label = if workflow_name.is_empty() {
                    "workflow".to_string()
                } else {
                    safe(&workflow_name).replace('\n', " ")
                };
                self.notice = if let Some(warning) = warning {
                    format!(
                        "Reloaded {label} (preferences not saved: {})",
                        safe(&warning).replace('\n', " ")
                    )
                } else {
                    format!("Reloaded {label}")
                };
            }
        }
        if self.mode == Mode::Commands {
            self.selected = selected_action
                .and_then(|selected| {
                    self.actions()
                        .iter()
                        .position(|(action, _)| *action == selected)
                })
                .unwrap_or(0);
        }
    }
    fn retry_turn(&self) -> Option<String> {
        if self.running || self.pending.is_some() {
            return None;
        }
        let session = self.session.as_ref()?;
        let tail = self.history.pages().last()?;
        if tail.range.end < session.next_sequence {
            return None;
        }
        tail.messages
            .last()
            .filter(|m| {
                matches!(
                    m.turn_state.as_str(),
                    "failed" | "cancelled" | "interrupted"
                )
            })
            .map(|m| m.turn_id.clone())
    }
    fn actions(&self) -> Vec<(Action, &'static str)> {
        let mut actions = vec![(Action::New, "New chat"), (Action::Switch, "Switch chat")];
        if self.can_switch_flow {
            actions.push((Action::SwitchFlow, "Switch flow (Ctrl+F / /flows)"));
        }
        if self.remote_badge.is_some() {
            actions.push((Action::Schedules, "Schedules (/schedules)"));
        }
        if self.retained {
            actions.push((Action::Save, "Save reply without running again"));
            actions.push((Action::Discard, "Discard unsaved reply"));
        } else if self.retry_turn().is_some() {
            actions.push((Action::Retry, "Retry failed turn"));
        }
        if self.observation.is_some() {
            actions.push((Action::Inspect, "Inspect current run"));
        }
        if self.scroll.get() != 0 {
            actions.push((Action::Latest, "Jump to the latest messages"));
        }
        if !self.copyable_messages().is_empty() {
            actions.push((Action::CopyLastReply, "Copy last reply (Ctrl+Y)"));
        }
        if self.supports_model_selection {
            actions.push((Action::SelectModel, "Select model (Ctrl+L)"));
        }
        actions.push((
            Action::ToggleExecution,
            if self.show_execution {
                "Hide execution panel (Ctrl+E)"
            } else {
                "Show execution panel (Ctrl+E)"
            },
        ));
        actions.push((
            Action::Reload,
            if self.running || self.pending.is_some() {
                "Queue workflow reload (/reload)"
            } else {
                "Reload workflow (/reload)"
            },
        ));
        actions.push((Action::Quit, "Quit"));
        actions
    }
    fn open_schedules(&mut self, controller: &ChatController) {
        self.selected = 0;
        self.confirm_delete_schedule = None;
        self.schedules_notice = None;
        if self.send(controller, ChatCommand::ListSchedules) {
            self.mode = Mode::Schedules;
        }
    }

    fn trigger_reload(&mut self, controller: &ChatController) -> bool {
        if self.retained {
            self.notice = "Save or discard the retained reply before reloading".into();
            return false;
        }
        match controller.reload() {
            Ok(ReloadDisposition::Started) => {
                self.notice = "Reloading workflow...".into();
                true
            }
            Ok(ReloadDisposition::Queued(_)) => {
                self.notice = "Queued workflow reload".into();
                true
            }
            Err(error) => {
                self.notice = error.to_string();
                false
            }
        }
    }
    fn act(&mut self, action: Action, controller: &ChatController) -> bool {
        self.confirm_delete_session = None;
        self.mode = Mode::Input;
        match action {
            Action::New | Action::Switch
                if controller.busy() || self.pending.is_some() || self.running || self.retained =>
            {
                self.notice =
                    "Cancel the current turn or recover its reply before switching".into();
            }
            Action::New => self.switch(None),
            Action::Switch => {
                self.sessions = None;
                self.sessions_after = None;
                self.selected = 0;
                if self.send(controller, ChatCommand::ListSessions { after: None }) {
                    self.mode = Mode::Sessions;
                }
            }
            Action::SelectModel if !self.supports_model_selection => {
                self.notice = "This chatflow does not expose model selection".into();
            }
            Action::SelectModel
                if controller.busy() || self.pending.is_some() || self.running || self.retained =>
            {
                self.notice =
                    "Cancel the current turn or recover its reply before switching model".into();
            }
            Action::SelectModel => {
                self.models = None;
                self.models_error = None;
                self.model_filter.clear();
                self.selected = 0;
                if self.send(controller, ChatCommand::ListModels) {
                    self.mode = Mode::Models;
                }
            }
            Action::CopyLastReply => self.copy_last_reply(),
            Action::Retry => {
                if let Some(turn_id) = self.retry_turn()
                    && self.send(controller, ChatCommand::Retry { turn_id })
                {
                    self.pending = Some(Admission::Retry);
                    self.observation = None;
                    self.notice = "Starting retry...".into();
                    self.scroll_to_latest();
                }
            }
            Action::Save => {
                self.send(controller, ChatCommand::Save);
            }
            Action::Discard => {
                self.send(controller, ChatCommand::Abandon);
            }
            Action::Inspect => {
                self.transcript.get_mut().evict_bodies();
                self.mouse_layout.set(MouseLayout::default());
                self.mode = Mode::Inspect;
            }
            Action::Latest => self.scroll_to_latest(),
            Action::ToggleExecution => self.show_execution = !self.show_execution,
            Action::Reload => {
                self.trigger_reload(controller);
            }
            Action::SwitchFlow => {
                self.switch_flow_requested = true;
                return true;
            }
            Action::Schedules => {
                self.open_schedules(controller);
            }
            Action::Quit => return true,
        }
        false
    }
    fn restore_input(&mut self, prompts: Vec<String>) {
        if prompts.is_empty() {
            return;
        }
        // Admission already bounded each side. Do not discard accepted text when their sum
        // exceeds the limit for a new edit.
        let mut restored = prompts.join("\n\n");
        if !self.editor.text.is_empty() {
            restored.push_str("\n\n");
        }
        self.editor.cursor += restored.len();
        restored.push_str(&self.editor.text);
        self.editor.text = restored;
        self.editor.revision = self.editor.revision.wrapping_add(1);
        self.history_nav = None;
    }

    fn record_recent_prompt(&mut self, prompt: &str) {
        if prompt.trim().is_empty() {
            return;
        }
        if self.recent_prompts.last().map(String::as_str) == Some(prompt) {
            return;
        }
        if self.recent_prompts.len() >= MAX_PROMPT_HISTORY {
            self.recent_prompts.remove(0);
        }
        self.recent_prompts.push(prompt.to_owned());
    }

    fn record_turn_prompt(&mut self, turn_id: &str, prompt: String) {
        if prompt.trim().is_empty() {
            return;
        }
        if let Some((_, prompts)) = self
            .session_prompts
            .iter_mut()
            .find(|(id, _)| id == turn_id)
        {
            prompts.push(prompt);
            return;
        }
        if self.session_prompts.len() >= MAX_PROMPT_HISTORY {
            self.session_prompts.remove(0);
        }
        self.session_prompts
            .push((turn_id.to_owned(), vec![prompt]));
    }

    fn prune_settled_session_prompts(&mut self) {
        self.session_prompts.retain(|(turn_id, _)| {
            !self.history.pages().iter().any(|page| {
                page.messages
                    .iter()
                    .any(|record| record.turn_id == *turn_id && record.turn_state != "running")
            })
        });
    }

    fn prompt_history_entries(&self, controller: &ChatController) -> Vec<PromptHistoryEntry> {
        let mut entries = Vec::new();
        for page in self.history.pages() {
            for record in &page.messages {
                if let DisplayMessage::User { content, .. } = &record.message
                    && !content.is_empty()
                {
                    entries.push(PromptHistoryEntry::from_text(content.clone()));
                }
            }
        }
        for (turn_id, prompts) in &self.session_prompts {
            let mut matching = self
                .history
                .pages()
                .iter()
                .flat_map(|page| &page.messages)
                .filter(|record| record.turn_id == *turn_id)
                .peekable();
            let has_turn = matching.peek().is_some();
            if matching.any(|record| record.turn_state != "running") {
                continue;
            }
            for prompt in prompts.iter().skip(usize::from(has_turn)) {
                entries.push(PromptHistoryEntry::from_owned(prompt.clone()));
            }
        }
        if let Some(session) = &self.session {
            for text in controller.pending_next_texts(&session.id) {
                if !text.trim().is_empty() && parse_slash_command(&text).is_none() {
                    entries.push(PromptHistoryEntry::from_owned(text.to_string()));
                }
            }
        }
        if entries.is_empty() {
            entries.extend(
                self.recent_prompts
                    .iter()
                    .cloned()
                    .map(PromptHistoryEntry::from_owned),
            );
        }
        entries
    }

    fn prompt_history_up(&mut self, controller: &ChatController) {
        if let Some(nav) = &mut self.history_nav {
            if !nav.pristine && self.editor.move_up() {
                return;
            }
            let mut idx = nav.index;
            while idx > 0 {
                idx -= 1;
                let Some(text) = load_prompt_entry(&mut nav.entries[idx], &mut self.notice) else {
                    return;
                };
                if text == self.editor.text {
                    continue;
                }
                let end = text.len();
                self.editor.set_text(text, end);
                nav.index = idx;
                nav.pristine = true;
                return;
            }
            return;
        }
        if self.editor.move_up() {
            return;
        }
        let mut entries = self.prompt_history_entries(controller);
        let Some(last) = entries.last_mut() else {
            return;
        };
        let Some(text) = load_prompt_entry(last, &mut self.notice) else {
            return;
        };
        let index = entries.len() - 1;
        let draft_text = self.editor.text.clone();
        let draft_cursor = self.editor.cursor;
        let end = text.len();
        self.editor.set_text(text, end);
        self.history_nav = Some(PromptHistoryNav {
            entries,
            index,
            draft_text,
            draft_cursor,
            pristine: true,
        });
    }

    fn prompt_history_down(&mut self) {
        let Some(nav) = &mut self.history_nav else {
            self.editor.move_down();
            return;
        };
        if !nav.pristine && self.editor.move_down() {
            return;
        }
        let mut idx = nav.index + 1;
        while idx < nav.entries.len() {
            let Some(text) = load_prompt_entry(&mut nav.entries[idx], &mut self.notice) else {
                return;
            };
            if text == self.editor.text {
                idx += 1;
                continue;
            }
            let end = text.len();
            self.editor.set_text(text, end);
            nav.index = idx;
            nav.pristine = true;
            return;
        }
        if let Some(nav) = self.history_nav.take() {
            self.editor.set_text(nav.draft_text, nav.draft_cursor);
        }
    }

    fn withdraw_last(&mut self, controller: &ChatController, queue: InputQueue) {
        let (text, label) = match queue {
            InputQueue::NextTurn => (
                self.session
                    .as_ref()
                    .and_then(|s| controller.withdraw_last_next(&s.id)),
                "next-turn input",
            ),
            InputQueue::Steering => (
                self.active
                    .as_ref()
                    .and_then(|p| controller.withdraw_last_steering(&p.invocation)),
                "steering input",
            ),
        };
        if let Some(text) = text {
            self.restore_input(vec![text]);
            self.notice = format!("Withdrew {label}");
        } else {
            self.notice = format!("No pending {label} to withdraw");
        }
    }

    fn enqueue(&mut self, controller: &ChatController, queue: InputQueue) {
        if self.editor.text.trim().is_empty() {
            return;
        }
        let text = self.editor.text.clone();
        let result = match queue {
            InputQueue::NextTurn => self
                .session
                .as_ref()
                .context(NextTurnClosedSnafu)
                .and_then(|s| controller.queue_next(&s.id, text.clone())),
            InputQueue::Steering => self
                .active
                .as_ref()
                .context(SteeringClosedSnafu)
                .and_then(|p| controller.steer(&p.invocation, text.clone())),
        };
        match result {
            Ok(_) => {
                self.record_recent_prompt(&text);
                if matches!(queue, InputQueue::Steering)
                    && let Some(active) = &self.active
                {
                    let turn_id = active.invocation.turn_id.clone();
                    self.record_turn_prompt(&turn_id, text);
                }
                self.editor = Editor::default();
                self.history_nav = None;
                self.notice.clear();
            }
            Err(error) => self.notice = error.to_string(),
        }
    }

    fn submit(&mut self, controller: &ChatController) {
        if self.editor.text.trim().is_empty() {
            return;
        }
        if let Some(command) = parse_slash_command(&self.editor.text) {
            match command {
                SlashCommand::Reload => {
                    if self.trigger_reload(controller) {
                        self.editor = Editor::default();
                        self.history_nav = None;
                        self.mode = Mode::Input;
                    }
                }
                SlashCommand::Flows => {
                    if self.can_switch_flow {
                        self.editor = Editor::default();
                        self.history_nav = None;
                        self.mode = Mode::Input;
                        self.switch_flow_requested = true;
                    } else {
                        self.notice =
                            "/flows is only available when attached to a multi-flow server".into();
                    }
                }
                SlashCommand::Schedules => {
                    if self.remote_badge.is_some() {
                        self.editor = Editor::default();
                        self.history_nav = None;
                        self.open_schedules(controller);
                    } else {
                        self.notice =
                            "/schedules is only available when attached to a server".into();
                    }
                }
                SlashCommand::Invalid(message) => {
                    self.notice = message.into();
                }
            }
            return;
        }
        if matches!(self.pending, Some(Admission::Queued(_))) {
            self.enqueue(controller, InputQueue::NextTurn);
            return;
        }
        if self.pending.is_some() || self.retained {
            self.notice = ChatRunError::Busy.to_string();
            return;
        }
        if self.running || controller.busy() {
            self.enqueue(controller, InputQueue::NextTurn);
            return;
        }
        if self.send(
            controller,
            ChatCommand::Submit {
                session_id: self.session.as_ref().map(|s| s.id.clone()),
                prompt: self.editor.text.clone(),
            },
        ) {
            self.pending = Some(Admission::Editor(self.editor.revision));
            self.observation = None;
            self.outcome.clear();
            self.mode = Mode::Input;
            self.notice = "Starting...".into();
            self.scroll_to_latest();
        }
    }
    fn present_result(
        &mut self,
        result: mf_chat::ConversationResult,
        saved: bool,
        indexed: Option<Vec<DisplayMessage>>,
    ) {
        if result.status != "failed" {
            self.preview = LivePreview::default();
        } else if !result.display_messages().is_empty() {
            // Keep the failed call's unfinished output alongside completed audit messages.
            let coverage = display::PreviewCoverage::new(&result);
            self.preview
                .segments
                .retain(|segment| !coverage.covers(segment));
            if self.preview.segments.is_empty() {
                self.preview = LivePreview::default();
            }
        }
        let status = PresentedResult::status(&result, saved);
        let messages = match result.update {
            mf_chat::MessageUpdate::Append { messages } => messages,
            mf_chat::MessageUpdate::ReplaceContext {
                display_messages, ..
            } => display_messages,
        };
        let (messages, warning) =
            indexed.map_or_else(|| display::stage(messages), |messages| (messages, None));
        if let Some(error) = warning {
            self.notice
                .push_str(&format!("; display cache unavailable: {error}"));
        }
        self.reply = Some(PresentedResult {
            messages,
            usages: result.usages,
            status,
        });
    }

    fn replace_preview(&mut self, preview: LivePreview) {
        let Some(invocation) = &preview.invocation else {
            return;
        };
        let turn = &invocation.turn_id;
        let current_ids = unique_preview_ids(&preview.segments);
        self.expanded_tools
            .extend(
                preview
                    .segments
                    .iter()
                    .enumerate()
                    .filter_map(|(i, segment)| {
                        if let Some(output) = &segment.output {
                            return (self.preview.segments.get(i).is_none()
                                && !current_ids.contains(output.tool_call_id.as_str()))
                            .then(|| tool_key(turn, &output.tool_call_id));
                        }
                        let tool = segment.tool.as_ref()?;
                        // Auto-open on the first argument, not on every delta after a manual fold.
                        let was_empty = self
                            .preview
                            .segments
                            .get(i)
                            .is_none_or(|old| old.text.is_empty());
                        (was_empty && !segment.text.is_empty()).then(|| {
                            tool.id
                                .as_deref()
                                .filter(|id| current_ids.contains(id))
                                .map_or_else(
                                    || preview_tool_key(turn, &segment.model_call_id, tool.index),
                                    |id| tool_key(turn, id),
                                )
                        })
                    }),
            );
        if self.preview.segments.is_empty() {
            self.preview = preview;
            return;
        }
        let previous_ids = unique_preview_ids(&self.preview.segments);
        let mut remapped = BTreeMap::new();
        // Snapshots of a running turn append segments in first-seen order.
        for (previous, next) in self.preview.segments.iter().zip(&preview.segments) {
            let (Some(tool), Some(current)) = (&previous.tool, &next.tool) else {
                continue;
            };
            if previous.model_call_id != next.model_call_id || tool.index != current.index {
                continue;
            }
            let before = tool.id.as_deref().filter(|id| previous_ids.contains(id));
            let after = current.id.as_deref().filter(|id| current_ids.contains(id));
            // Adopt an unambiguous ID without transferring state between two different calls.
            if before == after || (before.is_some() && after.is_some()) {
                continue;
            }
            let key = |id: Option<&str>| {
                id.map_or_else(
                    || preview_tool_key(turn, &previous.model_call_id, tool.index),
                    |id| tool_key(turn, id),
                )
            };
            remapped.insert(key(before), key(after));
        }
        let moved = remapped
            .iter()
            .filter(|(old, _)| self.expanded_tools.remove(*old))
            .map(|(_, new)| new.clone())
            .collect::<Vec<_>>();
        self.expanded_tools.extend(moved);
        if let Some(focused) = &mut self.focused_tool
            && let Some(key) = remapped.get(focused)
        {
            *focused = key.clone();
        }
        self.transcript.get_mut().remap_anchor(|key| {
            remapped.get(key).cloned().or_else(|| {
                let header = key.strip_suffix(":arguments")?;
                remapped.get(header).map(|key| format!("{key}:arguments"))
            })
        });
        self.preview = preview;
    }

    fn tool_executions(&self) -> BTreeMap<String, mf_chat::ToolExecution> {
        self.observation
            .as_ref()
            .map_or_else(BTreeMap::new, |run| run.reader.tool_metrics().snapshot())
    }

    fn is_compacting(&self) -> bool {
        self.running && self.compacting
    }

    fn shows_previews(&self) -> bool {
        self.reply.is_none() || (self.preview.incomplete && !self.preview.segments.is_empty())
    }

    fn tool_keys(&self) -> Vec<String> {
        let mut keys = Vec::new();
        let no_live = BTreeMap::new();
        for turn in self.history.pages().iter().flat_map(display::Page::turns) {
            for group in message_groups(turn.records.iter().map(|record| &record.message)) {
                keys.extend(group.tool_ids().map(|id| tool_key(turn.id, id)));
            }
            let no_executions = BTreeMap::new();
            keys.extend(
                live_messages(
                    turn.id,
                    turn.unfinished,
                    &no_executions,
                    &no_live,
                    &[],
                    turn.subagents,
                    &self.subagent_cache,
                )
                .messages
                .into_iter()
                .flat_map(|message| message.tools)
                .map(|tool| tool.key),
            );
        }
        let turn = self
            .latest_invocation
            .as_ref()
            .map_or("", |i| i.turn_id.as_str());
        if let Some(reply) = &self.reply {
            for group in message_groups(reply.messages.iter()) {
                keys.extend(group.tool_ids().map(|id| tool_key(turn, id)));
            }
        }
        if self.shows_previews() {
            let executions = if self.running {
                self.tool_executions()
            } else {
                BTreeMap::new()
            };
            let LiveMessages {
                messages,
                unmatched,
            } = live_messages(
                turn,
                &self.preview.segments,
                &executions,
                &self.preview.subagents,
                &self.preview.subagent_order,
                &[],
                &self.subagent_cache,
            );
            keys.extend(
                messages
                    .into_iter()
                    .flat_map(|message| message.tools)
                    .chain(unmatched)
                    .map(|tool| tool.key),
            );
        }
        let mut seen = BTreeSet::new();
        keys.retain(|key| seen.insert(key.clone()));
        keys
    }

    fn resolve_subagent_for_tool_key(&self, key: &str) -> Option<SubAgentFocus> {
        let current_turn = self
            .latest_invocation
            .as_ref()
            .map_or("", |i| i.turn_id.as_str());
        for path_key in self.preview.subagent_order.iter().rev() {
            if let Some(run) = self.preview.subagents.get(path_key)
                && run.parent_call_path_key.is_none()
                && tool_key(current_turn, &run.parent_tool_call_id) == key
            {
                return Some(SubAgentFocus::Live {
                    call_path_key: path_key.clone(),
                    label: run.agent_name.clone(),
                });
            }
        }
        for turn in self.history.pages().iter().flat_map(display::Page::turns) {
            for run in turn.subagents.iter().rev() {
                if run.parent_run_id.is_none() && tool_key(turn.id, &run.parent_tool_call_id) == key
                {
                    return Some(SubAgentFocus::Persisted {
                        run_id: run.id.clone(),
                        turn_id: turn.id.to_owned(),
                        label: run.agent_name.clone(),
                    });
                }
            }
        }
        None
    }

    fn open_focused_subagent(&mut self, controller: &ChatController) -> bool {
        let Some(focused) = self.focused_tool.as_deref() else {
            return false;
        };
        let Some(target) = self.resolve_subagent_for_tool_key(focused) else {
            return false;
        };
        if let SubAgentFocus::Persisted { run_id, .. } = &target
            && let Err(error) = controller.request_subagent(&mut self.subagent_cache, run_id)
        {
            self.notice = error.to_string();
        }
        self.subagent_stack.clear();
        self.subagent_stack.push(target);
        self.subagent_focused = None;
        self.subagent_focused_message = None;
        self.subagent_scroll.set(0);
        self.subagent_transcript.get_mut().clear();
        self.mode = Mode::SubAgent;
        true
    }

    fn subagent_tool_keys(&self) -> Vec<String> {
        let Some(current) = self.subagent_stack.last() else {
            return Vec::new();
        };
        let mut keys = Vec::new();
        match current {
            SubAgentFocus::Live { call_path_key, .. } => {
                if let Some(run) = self.preview.subagents.get(call_path_key) {
                    for msg in &run.messages {
                        if let mf_chat::ChatMessage::Assistant { tool_calls, .. } = msg {
                            for call in tool_calls.as_deref().unwrap_or_default() {
                                keys.push(tool_key(call_path_key, &call.id));
                            }
                        }
                    }
                }
            }
            SubAgentFocus::Persisted { run_id, .. } => {
                if let Some(page) = self.subagent_cache.get(run_id) {
                    for group in message_groups(page.messages.iter().map(|r| &r.message)) {
                        keys.extend(group.tool_ids().map(|id| tool_key(run_id, id)));
                    }
                }
            }
        }
        let mut seen = BTreeSet::new();
        keys.retain(|key| seen.insert(key.clone()));
        keys
    }

    fn focus_subagent_tool(&mut self, previous: bool) {
        self.subagent_focused_message = None;
        let keys = self.subagent_tool_keys();
        if keys.is_empty() {
            self.subagent_focused = None;
            return;
        }
        let current = self
            .subagent_focused
            .as_ref()
            .and_then(|key| keys.iter().position(|k| k == key));
        let index = match current {
            Some(index) if previous => (index + keys.len() - 1) % keys.len(),
            Some(index) => (index + 1) % keys.len(),
            None => keys.len() - 1,
        };
        let key = keys[index].clone();
        if self.subagent_transcript.get_mut().focus(&key) {
            self.subagent_scroll.set(1);
        }
        self.subagent_focused = Some(key);
    }

    fn toggle_subagent_tool(&mut self) {
        if self
            .subagent_focused
            .as_ref()
            .is_none_or(|key| !self.subagent_tool_keys().contains(key))
        {
            self.focus_subagent_tool(false);
        }
        if let Some(key) = &self.subagent_focused {
            if !self.subagent_expanded.remove(key) {
                self.subagent_expanded.insert(key.clone());
            }
            if self.subagent_transcript.get_mut().focus(key) {
                self.subagent_scroll.set(1);
            }
        }
    }

    fn open_nested_subagent(&mut self, controller: &ChatController) -> bool {
        let (Some(current), Some(focused)) =
            (self.subagent_stack.last(), self.subagent_focused.as_deref())
        else {
            return false;
        };
        let next = match current {
            SubAgentFocus::Live { call_path_key, .. } => self
                .preview
                .subagent_order
                .iter()
                .rev()
                .find_map(|child_key| {
                    let child = self.preview.subagents.get(child_key)?;
                    (child.parent_call_path_key.as_deref() == Some(call_path_key.as_str())
                        && tool_key(call_path_key, &child.parent_tool_call_id) == focused)
                        .then(|| SubAgentFocus::Live {
                            call_path_key: child_key.clone(),
                            label: child.agent_name.clone(),
                        })
                }),
            SubAgentFocus::Persisted {
                run_id, turn_id, ..
            } => self.subagent_cache.get(run_id).and_then(|page| {
                page.children
                    .iter()
                    .rev()
                    .find(|child| tool_key(run_id, &child.parent_tool_call_id) == focused)
                    .map(|child| SubAgentFocus::Persisted {
                        run_id: child.id.clone(),
                        turn_id: turn_id.clone(),
                        label: child.agent_name.clone(),
                    })
            }),
        };
        let Some(target) = next else {
            return false;
        };
        if let SubAgentFocus::Persisted { run_id, .. } = &target
            && let Err(error) = controller.request_subagent(&mut self.subagent_cache, run_id)
        {
            self.notice = error.to_string();
        }
        self.subagent_stack.push(target);
        self.subagent_focused = None;
        self.subagent_focused_message = None;
        self.subagent_scroll.set(0);
        self.subagent_transcript.get_mut().clear();
        true
    }

    fn pop_subagent(&mut self) {
        self.subagent_stack.pop();
        self.subagent_focused = None;
        self.subagent_focused_message = None;
        self.subagent_scroll.set(0);
        self.subagent_transcript.get_mut().clear();
        if self.subagent_stack.is_empty() {
            self.mode = Mode::Browse;
        }
    }

    fn needed_subagent_runs(&self) -> Vec<String> {
        let mut needed = Vec::new();
        if let Some(SubAgentFocus::Persisted { run_id, .. }) = self.subagent_stack.last() {
            needed.push(run_id.clone());
        }
        fn collect_inline_descendants(
            parent_id: &str,
            depth: usize,
            turn_runs: &[mf_chat::AgentRunSummary],
            needed: &mut Vec<String>,
        ) {
            if depth >= MAX_INLINE_SUBAGENT_DEPTH {
                return;
            }
            for child in turn_runs {
                if child.parent_run_id.as_deref() == Some(parent_id) {
                    needed.push(child.id.clone());
                    collect_inline_descendants(&child.id, depth + 1, turn_runs, needed);
                }
            }
        }
        for turn in self.history.pages().iter().flat_map(display::Page::turns) {
            for run in turn.subagents {
                if run.parent_run_id.is_none()
                    && self
                        .expanded_tools
                        .contains(&tool_key(turn.id, &run.parent_tool_call_id))
                {
                    needed.push(run.id.clone());
                    collect_inline_descendants(&run.id, 1, turn.subagents, &mut needed);
                }
            }
        }
        needed
    }

    fn focus_tool(&mut self, previous: bool) {
        self.focused_message = None;
        let keys = self.tool_keys();
        if keys.is_empty() {
            self.focused_tool = None;
            return;
        }
        let current = self
            .focused_tool
            .as_ref()
            .and_then(|key| keys.iter().position(|k| k == key));
        let index = match current {
            Some(index) if previous => (index + keys.len() - 1) % keys.len(),
            Some(index) => (index + 1) % keys.len(),
            None => keys.len() - 1,
        };
        let key = keys[index].clone();
        if self.transcript.get_mut().focus(&key) {
            self.scroll.set(1);
        }
        self.focused_tool = Some(key);
    }

    fn toggle_tool(&mut self) {
        if self
            .focused_tool
            .as_ref()
            .is_none_or(|key| !self.tool_keys().contains(key))
        {
            self.focus_tool(false);
        }
        if let Some(key) = &self.focused_tool {
            if !self.expanded_tools.remove(key) {
                self.expanded_tools.insert(key.clone());
            }
            if self.transcript.get_mut().focus(key) {
                self.scroll.set(1);
            }
        }
    }

    fn copyable_messages(&self) -> Vec<CopyTarget> {
        let mut targets = Vec::new();
        let no_executions = BTreeMap::new();
        let no_live = BTreeMap::new();
        for turn in self.history.pages().iter().flat_map(display::Page::turns) {
            for group in message_groups(turn.records.iter().map(|record| &record.message)) {
                let key = format!("message:{}", turn.records[group.index].id);
                push_message_group_copy_target(&mut targets, &key, group.message);
            }
            if turn.ends_turn && !turn.unfinished.is_empty() {
                for message in live_messages(
                    turn.id,
                    turn.unfinished,
                    &no_executions,
                    &no_live,
                    &[],
                    turn.subagents,
                    &self.subagent_cache,
                )
                .messages
                {
                    if let Some(text) = message.text.filter(|text| !text.is_empty()) {
                        let key = format!("turn:{}:unfinished:{}", turn.id, message.model_call_id);
                        targets.push(CopyTarget {
                            label_key: format!("{key}:label"),
                            role: "Assistant",
                            is_assistant: true,
                            source: CopySource::Text(text.clone()),
                        });
                    }
                }
            }
        }
        let turn = self
            .latest_invocation
            .as_ref()
            .map_or("", |invocation| invocation.turn_id.as_str());
        if let Some(prompt) = &self.active
            && !self.history.pages().iter().any(|page| {
                page.messages
                    .iter()
                    .any(|record| record.turn_id == prompt.invocation.turn_id)
            })
            && !prompt.text.is_empty()
        {
            targets.push(CopyTarget {
                label_key: format!("turn:{turn}:you:label"),
                role: user_label(prompt.placement),
                is_assistant: false,
                source: CopySource::Owned(prompt.text.clone()),
            });
        }
        if let Some(reply) = &self.reply {
            for group in message_groups(reply.messages.iter()) {
                let key = format!("turn:{turn}:display:{}", group.index);
                push_message_group_copy_target(&mut targets, &key, group.message);
            }
        }
        if self.shows_previews() {
            let executions = if self.running {
                self.tool_executions()
            } else {
                BTreeMap::new()
            };
            for message in live_messages(
                turn,
                &self.preview.segments,
                &executions,
                &self.preview.subagents,
                &self.preview.subagent_order,
                &[],
                &self.subagent_cache,
            )
            .messages
            {
                if let Some(text) = message.text.filter(|text| !text.is_empty()) {
                    let model = message.model_call_id;
                    let key = format!("turn:{turn}:preview:{}:{model}", model.len());
                    targets.push(CopyTarget {
                        label_key: format!("{key}:label"),
                        role: "Assistant",
                        is_assistant: true,
                        source: CopySource::Text(text.clone()),
                    });
                }
            }
        }
        targets
    }

    fn copyable_tool_text(&self, key: &str) -> Option<(&'static str, CopySource)> {
        let no_executions = BTreeMap::new();
        let no_live = BTreeMap::new();
        for turn in self.history.pages().iter().flat_map(display::Page::turns) {
            if let Some(found) = message_groups(turn.records.iter().map(|record| &record.message))
                .find_map(|group| tool_copy_source_from_group(&group, turn.id, key))
            {
                return Some(found);
            }
            if !turn.unfinished.is_empty()
                && let Some(found) = live_messages(
                    turn.id,
                    turn.unfinished,
                    &no_executions,
                    &no_live,
                    &[],
                    turn.subagents,
                    &self.subagent_cache,
                )
                .messages
                .iter()
                .flat_map(|message| message.tools.iter())
                .find_map(|tool| tool_copy_source_from_live(tool, key))
            {
                return Some(found);
            }
        }
        let turn = self
            .latest_invocation
            .as_ref()
            .map_or("", |invocation| invocation.turn_id.as_str());
        if let Some(reply) = &self.reply
            && let Some(found) = message_groups(reply.messages.iter())
                .find_map(|group| tool_copy_source_from_group(&group, turn, key))
        {
            return Some(found);
        }
        if self.shows_previews() {
            let executions = if self.running {
                self.tool_executions()
            } else {
                BTreeMap::new()
            };
            let LiveMessages {
                messages,
                unmatched,
            } = live_messages(
                turn,
                &self.preview.segments,
                &executions,
                &self.preview.subagents,
                &self.preview.subagent_order,
                &[],
                &self.subagent_cache,
            );
            return messages
                .iter()
                .flat_map(|message| message.tools.iter())
                .chain(unmatched.iter())
                .find_map(|tool| tool_copy_source_from_live(tool, key));
        }
        None
    }

    fn subagent_copyable_messages(&self) -> Vec<CopyTarget> {
        let mut targets = Vec::new();
        match self.subagent_stack.last() {
            Some(SubAgentFocus::Live { call_path_key, .. }) => {
                if let Some(run) = self.preview.subagents.get(call_path_key) {
                    let (staged, _) = display::stage(run.messages.clone());
                    for group in message_groups(staged.iter()) {
                        let key = format!("sub:live:{call_path_key}:{}", group.index);
                        push_message_group_copy_target(&mut targets, &key, group.message);
                    }
                    if !run.active_text.trim().is_empty() {
                        targets.push(CopyTarget {
                            label_key: "sub:live:streaming:label".into(),
                            role: "Assistant",
                            is_assistant: true,
                            source: CopySource::Owned(run.active_text.clone()),
                        });
                    }
                }
            }
            Some(SubAgentFocus::Persisted { run_id, .. }) => {
                if let Some(page) = self.subagent_cache.get(run_id) {
                    for group in message_groups(page.messages.iter().map(|record| &record.message))
                    {
                        let key = format!("sub:saved:{run_id}:{}", page.messages[group.index].id);
                        push_message_group_copy_target(&mut targets, &key, group.message);
                    }
                }
            }
            None => {}
        }
        targets
    }

    fn subagent_copyable_tool_text(&self, key: &str) -> Option<(&'static str, CopySource)> {
        match self.subagent_stack.last()? {
            SubAgentFocus::Live { call_path_key, .. } => {
                let run = self.preview.subagents.get(call_path_key)?;
                let (staged, _) = display::stage(run.messages.clone());
                message_groups(staged.iter())
                    .find_map(|group| tool_copy_source_from_group(&group, call_path_key, key))
            }
            SubAgentFocus::Persisted { run_id, .. } => {
                let page = self.subagent_cache.get(run_id)?;
                message_groups(page.messages.iter().map(|record| &record.message))
                    .find_map(|group| tool_copy_source_from_group(&group, run_id, key))
            }
        }
    }

    fn copy_source(&mut self, label: &str, source: &CopySource) {
        let text = match source.load() {
            Ok(text) => text,
            Err(error) => {
                self.notice = format!("Could not read {label}: {error}");
                return;
            }
        };
        if text.is_empty() {
            self.notice = format!("{label} is empty");
            return;
        }
        match self.clipboard.copy(&text) {
            Ok(()) => self.notice = format_copied_notice(label, &text),
            Err(error) => self.notice = format!("Could not copy {label}: {error}"),
        }
    }

    fn copy_target(&mut self, target: &CopyTarget) {
        let label = format!("{} message", target.role);
        self.copy_source(&label, &target.source);
    }

    fn copy_latest_from(&mut self, targets: &[CopyTarget]) {
        let target = targets
            .iter()
            .rfind(|target| target.is_assistant)
            .or_else(|| targets.last());
        if let Some(target) = target {
            self.copy_target(target);
        } else {
            self.notice = "No message to copy".into();
        }
    }

    fn copy_transcript_selection(&mut self, subagent: bool) -> bool {
        let extracted = if subagent {
            self.subagent_transcript.get_mut().extract_selection()
        } else {
            self.transcript.get_mut().extract_selection()
        };
        let Some(text) = extracted else {
            return false;
        };
        match self.clipboard.copy(&text) {
            Ok(()) => self.notice = format_copied_notice("selection", &text),
            Err(error) => self.notice = format!("Could not copy selection: {error}"),
        }
        true
    }

    fn copy_schedules_selection(&mut self) -> bool {
        let Some(notice) = self
            .schedules_selection
            .get_mut()
            .copy_to(self.clipboard.as_mut())
        else {
            return false;
        };
        self.schedules_notice = Some(notice);
        true
    }

    fn copy_last_reply(&mut self) {
        if self.copy_transcript_selection(false) {
            return;
        }
        let targets = self.copyable_messages();
        self.copy_latest_from(&targets);
    }

    fn copy_focused_or_latest(&mut self) {
        if self.copy_transcript_selection(false) {
            return;
        }
        let targets = self.copyable_messages();
        if let Some(focused) = self.focused_message.as_deref()
            && let Some(target) = targets.iter().find(|target| target.label_key == focused)
        {
            self.copy_target(target);
            return;
        }
        if let Some(focused_tool) = self.focused_tool.as_deref()
            && let Some((label, source)) = self.copyable_tool_text(focused_tool)
        {
            self.copy_source(label, &source);
            return;
        }
        self.copy_latest_from(&targets);
    }

    fn copy_message_by_key(&mut self, key: &str) -> bool {
        let targets = self.copyable_messages();
        let Some(target) = targets.iter().find(|target| target.label_key == key) else {
            return false;
        };
        self.copy_target(target);
        true
    }

    fn copy_subagent_focused_or_latest(&mut self) {
        if self.copy_transcript_selection(true) {
            return;
        }
        let targets = self.subagent_copyable_messages();
        if let Some(focused) = self.subagent_focused_message.as_deref()
            && let Some(target) = targets.iter().find(|target| target.label_key == focused)
        {
            self.copy_target(target);
            return;
        }
        if let Some(focused_tool) = self.subagent_focused.as_deref()
            && let Some((label, source)) = self.subagent_copyable_tool_text(focused_tool)
        {
            self.copy_source(label, &source);
            return;
        }
        self.copy_latest_from(&targets);
    }

    fn copy_subagent_message_by_key(&mut self, key: &str) -> bool {
        let targets = self.subagent_copyable_messages();
        let Some(target) = targets.iter().find(|target| target.label_key == key) else {
            return false;
        };
        self.copy_target(target);
        true
    }

    fn focus_message(&mut self, previous: bool) {
        self.focused_tool = None;
        let targets = self.copyable_messages();
        if targets.is_empty() {
            self.focused_message = None;
            return;
        }
        let index = next_focus_index(&targets, self.focused_message.as_deref(), previous);
        let key = targets[index].label_key.clone();
        if self.transcript.get_mut().focus(&key) {
            self.scroll.set(1);
        }
        self.focused_message = Some(key);
    }

    fn focus_subagent_message(&mut self, previous: bool) {
        self.subagent_focused = None;
        let targets = self.subagent_copyable_messages();
        if targets.is_empty() {
            self.subagent_focused_message = None;
            return;
        }
        let index = next_focus_index(&targets, self.subagent_focused_message.as_deref(), previous);
        let key = targets[index].label_key.clone();
        if self.subagent_transcript.get_mut().focus(&key) {
            self.subagent_scroll.set(1);
        }
        self.subagent_focused_message = Some(key);
    }

    fn scroll_to_latest(&mut self) {
        self.history.retry_on_scroll();
        self.scroll.set(0);
    }

    fn scroll_by(&mut self, up: bool, lines: usize) {
        self.history.retry_on_scroll();
        self.scroll.set(if up {
            self.scroll.get().saturating_add(lines)
        } else {
            self.scroll.get().saturating_sub(lines)
        });
    }

    fn toggle_tool_at(&mut self, key: String, position: crate::markdown::Position, inset: usize) {
        self.focused_message = None;
        self.focused_tool = Some(key.clone());
        let expanded = if self.expanded_tools.remove(&key) {
            false
        } else {
            self.expanded_tools.insert(key.clone());
            true
        };
        if self.scroll.get() == 0
            && expanded
            && self.transcript.get_mut().anchor_row(&key, position, inset)
        {
            self.scroll.set(1);
        }
    }

    fn handle_terminal_events<B: ratatui::backend::Backend>(
        &mut self,
        events: &mut Vec<Event>,
        terminal: &mut Terminal<B>,
        controller: &ChatController,
    ) -> Result<bool, B::Error> {
        for event in events.drain(..) {
            match event {
                Event::Resize(width, height) => {
                    self.transcript
                        .borrow_mut()
                        .update_image_picker(crate::images::terminal_picker());
                    terminal.resize(Rect::new(0, 0, width, height))?;
                }
                Event::Mouse(mouse) if self.mouse(mouse, controller) => return Ok(true),
                Event::Paste(text) if self.mode == Mode::Input => {
                    let rev = self.editor.revision;
                    self.editor
                        .insert(&text.replace("\r\n", "\n").replace('\r', "\n"));
                    if self.editor.revision != rev {
                        self.history_nav = None;
                    }
                }
                Event::Key(key) if self.key(key, controller) => return Ok(true),
                _ => {}
            }
        }
        Ok(false)
    }

    fn mouse(&mut self, mouse: MouseEvent, controller: &ChatController) -> bool {
        let position = Position::new(mouse.column, mouse.row);
        if !self.pending_confirmations.is_empty() && self.mode == Mode::Input {
            let transcript_viewport = self.transcript.get_mut().viewport;
            if transcript_viewport.contains(position) {
                match mouse.kind {
                    MouseEventKind::ScrollUp => self.scroll_by(true, 3),
                    MouseEventKind::ScrollDown => self.scroll_by(false, 3),
                    _ => {}
                }
            }
            return false;
        }
        match self.mode {
            Mode::Inspect => {
                self.inspector.handle_mouse(mouse);
                false
            }
            Mode::Commands | Mode::Sessions | Mode::Models => {
                self.mouse_popup(mouse.kind, position, controller)
            }
            Mode::Schedules => {
                if self.schedules_selection.get_mut().handle_mouse(mouse)
                    == SelectionMouseOutcome::CopyRequested
                {
                    self.copy_schedules_selection();
                }
                false
            }
            Mode::Input | Mode::Browse => {
                self.mouse_chat(mouse.kind, position);
                false
            }
            Mode::SubAgent => {
                self.mouse_subagent(mouse.kind, position);
                false
            }
        }
    }

    fn mouse_subagent(&mut self, kind: MouseEventKind, position: Position) {
        match kind {
            MouseEventKind::Drag(MouseButton::Left)
                if self.subagent_transcript.get_mut().is_dragging_selection() =>
            {
                let auto_scroll = self
                    .subagent_transcript
                    .get_mut()
                    .drag_selection_to(position.x, position.y);
                if auto_scroll > 0 {
                    self.subagent_scroll.set(
                        self.subagent_scroll
                            .get()
                            .saturating_add(auto_scroll as usize),
                    );
                } else if auto_scroll < 0 {
                    self.subagent_scroll.set(
                        self.subagent_scroll
                            .get()
                            .saturating_sub((-auto_scroll) as usize),
                    );
                }
                return;
            }
            MouseEventKind::Up(MouseButton::Left)
                if self.subagent_transcript.get_mut().is_dragging_selection() =>
            {
                self.subagent_transcript.get_mut().finish_selection();
                return;
            }
            MouseEventKind::Down(MouseButton::Right)
                if self.subagent_transcript.get_mut().has_selection() =>
            {
                self.copy_transcript_selection(true);
                return;
            }
            _ => {}
        }
        let viewport = self.subagent_transcript.get_mut().viewport;
        if !viewport.contains(position) {
            if kind == MouseEventKind::Down(MouseButton::Left) {
                self.subagent_transcript.get_mut().clear_selection();
            }
            return;
        }
        match kind {
            MouseEventKind::ScrollUp => {
                self.subagent_scroll
                    .set(self.subagent_scroll.get().saturating_add(3));
            }
            MouseEventKind::ScrollDown => {
                self.subagent_scroll
                    .set(self.subagent_scroll.get().saturating_sub(3));
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let hit = self
                    .subagent_transcript
                    .get_mut()
                    .row_at(position.x, position.y)
                    .map(|(key, pos, inset)| (key.to_owned(), pos, inset));
                if let Some((key, pos, inset)) = hit {
                    if self
                        .subagent_tool_keys()
                        .iter()
                        .any(|candidate| candidate == &key)
                    {
                        self.subagent_transcript.get_mut().clear_selection();
                        self.subagent_focused_message = None;
                        self.subagent_focused = Some(key.clone());
                        let expanded = if self.subagent_expanded.remove(&key) {
                            false
                        } else {
                            self.subagent_expanded.insert(key.clone());
                            true
                        };
                        if self.subagent_scroll.get() == 0
                            && expanded
                            && self
                                .subagent_transcript
                                .get_mut()
                                .anchor_row(&key, pos, inset)
                        {
                            self.subagent_scroll.set(1);
                        }
                    } else if self.copy_subagent_message_by_key(&key) {
                        self.subagent_transcript.get_mut().clear_selection();
                    } else {
                        self.subagent_transcript
                            .get_mut()
                            .start_selection_at(position.x, position.y);
                    }
                } else {
                    self.subagent_transcript
                        .get_mut()
                        .start_selection_at(position.x, position.y);
                }
            }
            _ => {}
        }
    }

    fn mouse_popup(
        &mut self,
        kind: MouseEventKind,
        position: Position,
        controller: &ChatController,
    ) -> bool {
        let Some(popup) = self
            .mouse_layout
            .get()
            .popup
            .filter(|popup| popup.mode == self.mode && !popup.area.is_empty())
        else {
            return false;
        };
        let count = match self.mode {
            Mode::Commands => self.actions().len(),
            Mode::Sessions => self.session_rows().len(),
            Mode::Models => self.model_rows().len(),
            _ => return false,
        };
        match kind {
            MouseEventKind::ScrollUp if popup.area.contains(position) => {
                self.confirm_delete_session = None;
                self.selected = self.selected.saturating_sub(1);
            }
            MouseEventKind::ScrollDown if popup.area.contains(position) => {
                self.confirm_delete_session = None;
                self.selected = self.selected.saturating_add(1).min(count.saturating_sub(1));
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.confirm_delete_session = None;
                if !popup.area.contains(position) {
                    if self.mode == Mode::Models {
                        self.model_filter.clear();
                    }
                    self.mode = Mode::Input;
                    return false;
                }
                if !popup.list.contains(position) {
                    return false;
                }
                let index = popup
                    .offset
                    .saturating_add(usize::from(position.y - popup.list.y));
                if index >= popup.rows || index >= count {
                    return false;
                }
                match self.mode {
                    Mode::Commands => {
                        if let Some((action, _)) = self.actions().get(index) {
                            self.selected = index;
                            return self.act(*action, controller);
                        }
                    }
                    Mode::Sessions => {
                        self.selected = index;
                        self.choose_session(controller);
                    }
                    Mode::Models if index < self.filtered_models().len() => {
                        self.selected = index;
                        self.choose_model(controller);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        false
    }

    fn mouse_chat(&mut self, kind: MouseEventKind, position: Position) {
        match kind {
            MouseEventKind::Drag(MouseButton::Left)
                if self.transcript.get_mut().is_dragging_selection() =>
            {
                let auto_scroll = self
                    .transcript
                    .get_mut()
                    .drag_selection_to(position.x, position.y);
                if auto_scroll > 0 {
                    self.scroll_by(true, auto_scroll as usize);
                } else if auto_scroll < 0 {
                    self.scroll_by(false, (-auto_scroll) as usize);
                }
                return;
            }
            MouseEventKind::Up(MouseButton::Left)
                if self.transcript.get_mut().is_dragging_selection() =>
            {
                self.transcript.get_mut().finish_selection();
                return;
            }
            MouseEventKind::Down(MouseButton::Right)
                if self.transcript.get_mut().has_selection() =>
            {
                self.copy_transcript_selection(false);
                return;
            }
            _ => {}
        }
        let transcript_viewport = self.transcript.get_mut().viewport;
        if transcript_viewport.contains(position) {
            match kind {
                MouseEventKind::ScrollUp => self.scroll_by(true, 3),
                MouseEventKind::ScrollDown => self.scroll_by(false, 3),
                MouseEventKind::Down(MouseButton::Left) => {
                    let hit = self
                        .transcript
                        .get_mut()
                        .row_at(position.x, position.y)
                        .map(|(key, pos, inset)| (key.to_owned(), pos, inset));
                    if let Some((key, pos, inset)) = hit {
                        if self.tool_keys().iter().any(|candidate| candidate == &key) {
                            self.transcript.get_mut().clear_selection();
                            self.toggle_tool_at(key, pos, inset);
                        } else if self.copy_message_by_key(&key) {
                            self.transcript.get_mut().clear_selection();
                        } else {
                            self.transcript
                                .get_mut()
                                .start_selection_at(position.x, position.y);
                        }
                    } else {
                        self.transcript
                            .get_mut()
                            .start_selection_at(position.x, position.y);
                    }
                }
                _ => {}
            }
            return;
        }
        if kind == MouseEventKind::Down(MouseButton::Left) {
            self.transcript.get_mut().clear_selection();
            if self.mode == Mode::Browse && self.mouse_layout.get().editor.contains(position) {
                self.mode = Mode::Input;
            }
        }
    }

    fn key(&mut self, key: KeyEvent, controller: &ChatController) -> bool {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('q') => return true,
                KeyCode::Char('c') => {
                    if self.mode == Mode::Inspect && self.inspector.handle_copy_key(&key) {
                        return false;
                    }
                    if !self.running && self.pending.is_none() {
                        let copied = match self.mode {
                            Mode::Input | Mode::Browse => self.copy_transcript_selection(false),
                            Mode::SubAgent => self.copy_transcript_selection(true),
                            Mode::Schedules => self.copy_schedules_selection(),
                            _ => false,
                        };
                        if copied {
                            return false;
                        }
                    }
                    controller.cancel();
                    self.notice = "Cancellation requested".into();
                    return false;
                }
                KeyCode::Char('p') => {
                    self.confirm_delete_session = None;
                    self.mode = Mode::Commands;
                    self.selected = 0;
                    return false;
                }
                KeyCode::Char('n') => return self.act(Action::New, controller),
                KeyCode::Char('s') => return self.act(Action::Switch, controller),
                KeyCode::Char('f') if self.can_switch_flow => {
                    self.switch_flow_requested = true;
                    return true;
                }
                KeyCode::Char('l') => return self.act(Action::SelectModel, controller),
                KeyCode::Char('e') => {
                    self.show_execution = !self.show_execution;
                    return false;
                }
                KeyCode::Char('t') if !matches!(self.mode, Mode::Inspect | Mode::SubAgent) => {
                    self.toggle_tool();
                    return false;
                }
                KeyCode::Char('t') if self.mode == Mode::SubAgent => {
                    self.toggle_subagent_tool();
                    return false;
                }
                KeyCode::Char('y') if self.mode == Mode::Input => {
                    self.copy_last_reply();
                    return false;
                }
                KeyCode::Char('y') if self.mode == Mode::Browse => {
                    self.copy_focused_or_latest();
                    return false;
                }
                KeyCode::Char('y') if self.mode == Mode::SubAgent => {
                    self.copy_subagent_focused_or_latest();
                    return false;
                }
                KeyCode::Char('y') if self.mode == Mode::Schedules => {
                    self.copy_schedules_selection();
                    return false;
                }
                KeyCode::Char('y') if self.mode == Mode::Inspect => {
                    self.inspector.handle_copy_key(&key);
                    return false;
                }
                KeyCode::Char('u') if self.mode == Mode::Input => {
                    self.editor.clear();
                    self.history_nav = None;
                    return false;
                }
                _ => {}
            }
        }
        if !self.pending_confirmations.is_empty() && self.mode == Mode::Input {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    let can_approve = self.pending_confirmations.first().is_some_and(|req| {
                        self.visible_confirmation_id.borrow().as_deref() == Some(req.id.as_str())
                    });
                    if can_approve {
                        self.respond_tool_confirmation(true, controller);
                    } else {
                        self.notice = "Tool confirmation is not visible; enlarge terminal to view before approving".into();
                    }
                    return false;
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.respond_tool_confirmation(false, controller);
                    return false;
                }
                KeyCode::PageUp => {
                    self.scroll_by(true, 5);
                    return false;
                }
                KeyCode::PageDown => {
                    self.scroll_by(false, 5);
                    return false;
                }
                _ => return false,
            }
        }
        match self.mode {
            Mode::Inspect => {
                if self.inspector.handle_copy_key(&key) {
                    return false;
                }
                if key.code == KeyCode::Esc {
                    if !self.inspector.dismiss_overlay() {
                        self.mode = Mode::Input;
                    }
                } else if let Some(run) = &self.observation {
                    self.inspector.handle_key(key.code, &run.reader);
                }
            }
            Mode::Commands => {
                let count = self.actions().len();
                match key.code {
                    KeyCode::Esc => self.mode = Mode::Input,
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.selected = self.selected.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.selected = (self.selected + 1).min(count.saturating_sub(1));
                    }
                    KeyCode::Enter => {
                        if let Some((action, _)) = self.actions().get(self.selected) {
                            return self.act(*action, controller);
                        }
                    }
                    _ => {}
                }
            }
            Mode::Sessions => {
                let count = self.session_rows().len();
                let pending_delete = self.confirm_delete_session.take();
                match key.code {
                    KeyCode::Esc => {
                        if pending_delete.is_none() {
                            self.mode = Mode::Input;
                        }
                    }
                    KeyCode::Char('n' | 'N') if pending_delete.is_some() => {}
                    KeyCode::Char('y' | 'Y') if pending_delete.is_some() => {
                        if let Some(pending_id) = pending_delete
                            && self.selected_session().is_some_and(|s| s.id == pending_id)
                        {
                            self.send(
                                controller,
                                ChatCommand::DeleteSession {
                                    session_id: pending_id,
                                },
                            );
                        }
                    }
                    KeyCode::Char('d') | KeyCode::Delete => {
                        if let Some(session) = self.selected_session() {
                            if pending_delete.as_deref() == Some(session.id.as_str()) {
                                self.send(
                                    controller,
                                    ChatCommand::DeleteSession {
                                        session_id: session.id.clone(),
                                    },
                                );
                            } else {
                                self.confirm_delete_session = Some(session.id.clone());
                            }
                        }
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.selected = self.selected.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.selected = (self.selected + 1).min(count.saturating_sub(1));
                    }
                    KeyCode::Enter => self.choose_session(controller),
                    _ => {}
                }
            }
            Mode::Models => {
                let count = self.model_rows().len();
                match key.code {
                    KeyCode::Esc => {
                        if !self.model_filter.is_empty() {
                            self.model_filter.clear();
                            self.selected = 0;
                        } else {
                            self.mode = Mode::Input;
                        }
                    }
                    KeyCode::Up => self.selected = self.selected.saturating_sub(1),
                    KeyCode::Down => {
                        self.selected = (self.selected + 1).min(count.saturating_sub(1))
                    }
                    KeyCode::PageUp => self.selected = self.selected.saturating_sub(10),
                    KeyCode::PageDown => {
                        self.selected = (self.selected + 10).min(count.saturating_sub(1))
                    }
                    KeyCode::Backspace => {
                        if self.model_filter.pop().is_some() {
                            self.selected = 0;
                        }
                    }
                    KeyCode::Char(c)
                        if !key
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        self.model_filter.push(c);
                        self.selected = 0;
                    }
                    KeyCode::Enter => self.choose_model(controller),
                    _ => {}
                }
            }
            Mode::Schedules => {
                if key.code != KeyCode::Char('d') {
                    self.confirm_delete_schedule = None;
                }
                match key.code {
                    KeyCode::Esc => {
                        if self.schedules_selection.get_mut().has_selection() {
                            self.schedules_selection.get_mut().clear();
                        } else {
                            self.confirm_delete_schedule = None;
                            self.mode = Mode::Input;
                        }
                    }
                    KeyCode::Char('y') if self.schedules_selection.get_mut().has_selection() => {
                        self.copy_schedules_selection();
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.selected = self.selected.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if !self.schedules.is_empty() {
                            self.selected = (self.selected + 1).min(self.schedules.len() - 1);
                        }
                    }
                    KeyCode::Char('g') => {
                        self.schedules_notice = Some("Refreshing schedules...".into());
                        self.send(controller, ChatCommand::ListSchedules);
                    }
                    KeyCode::Char('p') => {
                        if let Some(schedule) = self.schedules.get(self.selected).cloned() {
                            self.send(
                                controller,
                                ChatCommand::ToggleSchedule {
                                    id: schedule.id,
                                    enabled: !schedule.enabled,
                                },
                            );
                        }
                    }
                    KeyCode::Char('d') => {
                        if let Some(schedule) = self.schedules.get(self.selected).cloned() {
                            if self.confirm_delete_schedule.as_deref() == Some(schedule.id.as_str())
                            {
                                self.confirm_delete_schedule = None;
                                self.send(
                                    controller,
                                    ChatCommand::DeleteSchedule { id: schedule.id },
                                );
                            } else {
                                let label =
                                    crate::remote::schedules_ui::schedule_display_name(&schedule);
                                self.confirm_delete_schedule = Some(schedule.id);
                                self.schedules_notice =
                                    Some(format!("Press 'd' again to delete schedule `{label}`"));
                            }
                        }
                    }
                    KeyCode::Enter => {
                        if let Some(schedule) = self.schedules.get(self.selected).cloned() {
                            if let Some(session_id) = schedule.last_session_id {
                                self.mode = Mode::Input;
                                self.confirm_delete_schedule = None;
                                self.send(
                                    controller,
                                    ChatCommand::Load {
                                        session_id,
                                        before: None,
                                    },
                                );
                            } else {
                                let label =
                                    crate::remote::schedules_ui::schedule_display_name(&schedule);
                                self.schedules_notice = Some(format!(
                                    "Schedule `{label}` has not created a session yet"
                                ));
                            }
                        }
                    }
                    _ => {}
                }
            }
            Mode::Input => match key.code {
                KeyCode::Esc => {
                    if self.transcript.get_mut().has_selection() {
                        self.transcript.get_mut().clear_selection();
                    } else {
                        self.mode = Mode::Browse;
                    }
                }
                KeyCode::Up
                    if (self.running || matches!(self.pending, Some(Admission::Queued(_))))
                        && key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    self.withdraw_last(controller, InputQueue::NextTurn)
                }
                KeyCode::Down if self.running && key.modifiers.contains(KeyModifiers::ALT) => {
                    self.withdraw_last(controller, InputQueue::Steering)
                }
                KeyCode::Up
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.prompt_history_up(controller)
                }
                KeyCode::Down
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    self.prompt_history_down()
                }
                KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::ALT) => {
                    self.enqueue(controller, InputQueue::Steering)
                }
                KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => {
                    self.submit(controller)
                }
                KeyCode::Enter => {
                    let rev = self.editor.revision;
                    self.editor.insert("\n");
                    if self.editor.revision != rev {
                        self.history_nav = None;
                    }
                }
                KeyCode::PageUp => self.scroll_by(true, 10),
                KeyCode::PageDown => self.scroll_by(false, 10),
                _ => {
                    let rev = self.editor.revision;
                    let cur = self.editor.cursor;
                    self.editor.key(key);
                    if self.editor.revision != rev {
                        self.history_nav = None;
                    } else if self.editor.cursor != cur
                        && let Some(nav) = &mut self.history_nav
                    {
                        nav.pristine = false;
                    }
                }
            },
            Mode::Browse => match key.code {
                KeyCode::Tab | KeyCode::Char('j') => self.focus_tool(false),
                KeyCode::BackTab | KeyCode::Char('k') => self.focus_tool(true),
                KeyCode::Char('[') => self.focus_message(true),
                KeyCode::Char(']') => self.focus_message(false),
                KeyCode::Char('y') => self.copy_focused_or_latest(),
                KeyCode::Char(' ') => self.toggle_tool(),
                KeyCode::Char('o') => {
                    self.open_focused_subagent(controller);
                }
                KeyCode::Enter => {
                    if !self.open_focused_subagent(controller) {
                        self.submit(controller);
                    }
                }
                KeyCode::Char('i') => {
                    self.transcript.get_mut().clear_selection();
                    self.mode = Mode::Input;
                }
                KeyCode::Esc => {
                    if self.transcript.get_mut().has_selection() {
                        self.transcript.get_mut().clear_selection();
                    } else {
                        self.mode = Mode::Input;
                    }
                }
                KeyCode::Up => self.scroll_by(true, 1),
                KeyCode::Down => self.scroll_by(false, 1),
                KeyCode::PageUp => self.scroll_by(true, 10),
                KeyCode::PageDown => self.scroll_by(false, 10),
                KeyCode::End => self.scroll_to_latest(),
                _ => {}
            },
            Mode::SubAgent => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y')
                    if !self.pending_confirmations.is_empty() =>
                {
                    let can_approve = self.pending_confirmations.first().is_some_and(|req| {
                        self.visible_confirmation_id.borrow().as_deref() == Some(req.id.as_str())
                    });
                    if can_approve {
                        self.respond_tool_confirmation(true, controller);
                    } else {
                        self.notice = "Tool confirmation is not visible; enlarge terminal to view before approving".into();
                    }
                }
                KeyCode::Char('n') | KeyCode::Char('N')
                    if !self.pending_confirmations.is_empty() =>
                {
                    self.respond_tool_confirmation(false, controller);
                }
                KeyCode::Esc => {
                    if self.subagent_transcript.get_mut().has_selection() {
                        self.subagent_transcript.get_mut().clear_selection();
                    } else {
                        self.pop_subagent();
                    }
                }
                KeyCode::Backspace => self.pop_subagent(),
                KeyCode::Tab | KeyCode::Char('j') => self.focus_subagent_tool(false),
                KeyCode::BackTab | KeyCode::Char('k') => self.focus_subagent_tool(true),
                KeyCode::Char('[') => self.focus_subagent_message(true),
                KeyCode::Char(']') => self.focus_subagent_message(false),
                KeyCode::Char('y') => self.copy_subagent_focused_or_latest(),
                KeyCode::Char(' ') => self.toggle_subagent_tool(),
                KeyCode::Enter | KeyCode::Char('o') => {
                    self.open_nested_subagent(controller);
                }
                KeyCode::Up => {
                    self.subagent_scroll
                        .set(self.subagent_scroll.get().saturating_add(1));
                }
                KeyCode::Down => {
                    self.subagent_scroll
                        .set(self.subagent_scroll.get().saturating_sub(1));
                }
                KeyCode::PageUp => {
                    self.subagent_scroll
                        .set(self.subagent_scroll.get().saturating_add(10));
                }
                KeyCode::PageDown => {
                    self.subagent_scroll
                        .set(self.subagent_scroll.get().saturating_sub(10));
                }
                KeyCode::End => self.subagent_scroll.set(0),
                _ => {}
            },
        }
        false
    }
    fn filtered_models(&self) -> Vec<&mf_chat::ModelInfo> {
        let Some(models) = &self.models else {
            return Vec::new();
        };
        let query = self.model_filter.trim().to_ascii_lowercase();
        if query.is_empty() {
            return models.iter().collect();
        }
        models
            .iter()
            .filter(|model| {
                model.id.to_ascii_lowercase().contains(&query)
                    || model
                        .name
                        .as_deref()
                        .is_some_and(|name| name.to_ascii_lowercase().contains(&query))
            })
            .collect()
    }
    fn model_rows(&self) -> Vec<String> {
        if let Some(error) = &self.models_error {
            return vec![format!(
                "Could not load models: {}",
                safe(error).replace('\n', " ")
            )];
        }
        let Some(models) = &self.models else {
            return vec!["Loading models...".into()];
        };
        if models.is_empty() {
            return vec!["No models returned by provider".into()];
        }
        let filtered = self.filtered_models();
        if filtered.is_empty() {
            return vec!["No matching models".into()];
        }
        filtered
            .into_iter()
            .map(|model| {
                let mut label = safe(&model.id).replace('\n', " ");
                if let Some(window) = model.context_window.and_then(|v| u64::try_from(v).ok()) {
                    label.push_str(&format!(" ({})", format_token_count(window)));
                }
                if self.active_model.as_deref() == Some(model.id.as_str()) {
                    label.push_str(" [current]");
                }
                label
            })
            .collect()
    }
    fn choose_model(&mut self, controller: &ChatController) {
        let selected_id = self
            .filtered_models()
            .get(self.selected)
            .map(|model| model.id.clone());
        let Some(model) = selected_id else {
            return;
        };
        self.mode = Mode::Input;
        self.model_filter.clear();
        if self.active_model.as_deref() == Some(model.as_str()) {
            self.notice = format!("Model unchanged ({})", safe(&model).replace('\n', " "));
            return;
        }
        self.send(controller, ChatCommand::SelectModel { model });
    }
    fn selected_session(&self) -> Option<&Session> {
        self.sessions.as_ref()?.sessions.get(self.selected)
    }
    fn session_rows(&self) -> Vec<String> {
        let Some(page) = &self.sessions else {
            return vec!["Loading...".into()];
        };
        let mut rows: Vec<_> = page
            .sessions
            .iter()
            .map(|session| safe(&session.title).replace('\n', " "))
            .collect();
        if page.next_after.is_some() {
            rows.push("More chats...".into());
        }
        if self.sessions_after.is_some() {
            rows.push("First page".into());
        }
        if rows.is_empty() {
            rows.push("No saved chats yet".into());
        }
        rows
    }
    fn choose_session(&mut self, controller: &ChatController) {
        let Some(page) = &self.sessions else {
            return;
        };
        if let Some(session) = page.sessions.get(self.selected).cloned() {
            self.switch(Some(session));
            self.load_latest(controller);
        } else {
            let next = if self.selected == page.sessions.len() {
                page.next_after.clone()
            } else {
                None
            };
            self.sessions_after = next.clone();
            self.sessions = None;
            self.send(controller, ChatCommand::ListSessions { after: next });
        }
    }
    fn pending_inputs(&self, controller: &ChatController) -> PendingInputs {
        PendingInputs {
            steering: self.active.as_ref().map_or_else(Vec::new, |p| {
                controller.pending_steering_texts(&p.invocation)
            }),
            next: self
                .session
                .as_ref()
                .map_or_else(Vec::new, |s| controller.pending_next_texts(&s.id)),
        }
    }
    fn draw(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<Box<dyn Write>>>,
        controller: &ChatController,
    ) -> Result<(), ChatRunError> {
        self.transcript
            .get_mut()
            .flush_images(&mut io::stderr())
            .context(IoSnafu {
                operation: "release retired terminal images",
            })?;
        if self.mode == Mode::Inspect {
            self.visible_confirmation_id.borrow_mut().take();
            if let Some(observation) = &self.observation {
                return self
                    .inspector
                    .draw(terminal, observation)
                    .map_err(Into::into);
            }
            self.mode = Mode::Input;
        }
        if let Err(error) = self.history.poll() {
            self.notice = error.to_string();
        }
        if let Err(error) = self.subagent_cache.poll() {
            self.notice = error.to_string();
        }
        let pending = self.pending_inputs(controller);
        terminal
            .draw(|frame| self.render(frame, &pending))
            .context(IoSnafu {
                operation: "draw chat",
            })?;
        self.request_visible_history(controller);
        Ok(())
    }

    fn request_visible_history(&mut self, controller: &ChatController) {
        if matches!(self.mode, Mode::Input | Mode::Browse)
            && let Some(session) = &self.session
            && let Some(range) = self.transcript.get_mut().history_demand.take()
            && let Err(error) = controller.request_history(&mut self.history, &session.id, range)
        {
            self.notice = error.to_string();
        }
        for run_id in self.needed_subagent_runs() {
            if let Err(error) = controller.request_subagent(&mut self.subagent_cache, &run_id) {
                self.notice = error.to_string();
                break;
            }
        }
    }
    fn render(&self, frame: &mut ratatui::Frame, pending: &PendingInputs) {
        self.visible_confirmation_id.borrow_mut().take();
        if self.mode == Mode::SubAgent {
            self.render_subagent_view(frame);
            return;
        }
        let area = frame.area();
        let input = self.editor.display(self.mode == Mode::Input);
        let input_lines = Paragraph::new(input.clone())
            .wrap(Wrap { trim: false })
            .line_count(area.width.saturating_sub(2));
        let input_height = (input_lines as u16)
            .saturating_add(2)
            .clamp(3, (area.height / 3).max(3));
        let queue_height = pending.height(area.height.saturating_sub(input_height + 3));
        let confirm_max_height = area.height.saturating_sub(input_height + queue_height + 5);
        let confirm_height = self.pending_confirmations.first().map_or(0, |req| {
            tool_confirmation_bar_height(
                req,
                self.pending_confirmations.len(),
                area.width,
                confirm_max_height,
            )
        });
        let [header, body, queue, confirm_area, input_area, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(queue_height),
            Constraint::Length(confirm_height),
            Constraint::Length(input_height),
            Constraint::Length(2),
        ])
        .areas(area);
        let title = self
            .session
            .as_ref()
            .map_or("New chat", |s| s.title.as_str());
        let header_text = if let Some(model) = &self.active_model {
            format!(
                "mf chat  /  {}  ·  {}",
                safe(title),
                safe(model).replace('\n', " ")
            )
        } else if self.loading_default_model {
            format!("mf chat  /  {}  ·  selecting model...", safe(title))
        } else {
            format!("mf chat  /  {}", safe(title))
        };
        let mut header_spans = vec![Span::styled(
            header_text,
            Style::default().fg(Color::DarkGray),
        )];
        if let Some(window) = self.active_context_window.filter(|&window| window > 0) {
            let (label, color) = format_context_usage(self.context_tokens, window);
            header_spans.push(Span::styled("  ·  ", Style::default().fg(Color::DarkGray)));
            header_spans.push(Span::styled(label, Style::default().fg(color)));
        }
        if let Some((endpoint, conn)) = &self.remote_badge {
            let (dot, color, suffix) = match conn {
                crate::remote::ConnectionState::Connected => ("●", Color::Green, String::new()),
                crate::remote::ConnectionState::Connecting => {
                    ("◌", Color::Yellow, " connecting...".into())
                }
                crate::remote::ConnectionState::Reconnecting { attempt, .. } => {
                    ("◌", Color::Yellow, format!(" reconnecting #{attempt}..."))
                }
                crate::remote::ConnectionState::Disconnected { .. } => {
                    ("✕", Color::Red, " disconnected".into())
                }
            };
            header_spans.push(Span::styled("  ·  ", Style::default().fg(Color::DarkGray)));
            header_spans.push(Span::styled(format!("{dot} "), Style::default().fg(color)));
            header_spans.push(Span::styled(
                format!("{endpoint}{suffix}"),
                Style::default().fg(Color::DarkGray),
            ));
        }
        frame.render_widget(Paragraph::new(Line::from(header_spans)), header);
        let body = if self.show_execution
            && (self.pending.is_some() || self.active.is_some() || self.observation.is_some())
        {
            let (chat, panel) = execution_areas(body);
            let inner = if panel.height > 1 {
                let block = Block::bordered().title(" Flow execution ");
                let inner = block.inner(panel);
                frame.render_widget(block, panel);
                inner
            } else {
                panel
            };
            if let Some(observation) = &self.observation {
                self.inspector.render_execution(frame, inner, observation);
            } else {
                self.inspector.hide_pips();
                frame.render_widget(Paragraph::new("Flow: Starting..."), inner);
            }
            chat
        } else {
            self.inspector.hide_pips();
            body
        };
        let mut transcript = self.transcript.borrow_mut();
        transcript.begin(body.width);
        let current_turn = self
            .latest_invocation
            .as_ref()
            .map_or("", |invocation| invocation.turn_id.as_str());
        let executions = self.tool_executions();
        let no_executions = BTreeMap::new();
        let no_live_subagents = BTreeMap::new();
        let focused_item = self
            .focused_message
            .as_deref()
            .or(self.focused_tool.as_deref());
        let mut end = 0;
        for page in self.history.pages() {
            if end < page.range.start {
                transcript.history_gap(end..page.range.start);
            }
            end = page.range.end;
            for slice in page.turns() {
                let turn = slice.id;
                let records = slice.records;
                let executions = if turn == current_turn {
                    &executions
                } else {
                    &no_executions
                };
                for group in message_groups(records.iter().map(|record| &record.message)) {
                    let key = format!("message:{}", records[group.index].id);
                    render_message_group(
                        &mut transcript,
                        &key,
                        &group,
                        turn,
                        executions,
                        slice.subagents,
                        &self.subagent_cache,
                        &self.expanded_tools,
                        focused_item,
                    );
                }
                if !slice.ends_turn {
                    continue;
                }
                let mut metadata = vec![];
                if !slice.unfinished.is_empty() {
                    for message in live_messages(
                        turn,
                        slice.unfinished,
                        &no_executions,
                        &no_live_subagents,
                        &[],
                        slice.subagents,
                        &self.subagent_cache,
                    )
                    .messages
                    {
                        let key = format!("turn:{turn}:unfinished:{}", message.model_call_id);
                        group_gap(&mut transcript, &key);
                        render_assistant(
                            &mut transcript,
                            &key,
                            message.text,
                            message.tools,
                            None,
                            &self.expanded_tools,
                            focused_item,
                        );
                    }
                    metadata.push(Line::styled(
                        "Response unfinished",
                        Style::default().fg(Color::Yellow),
                    ));
                }
                if let Some(usages) = slice.usages {
                    let calls = crate::performance::conversation_calls(usages);
                    let mut line = crate::performance::footer(&calls, body.width);
                    if let Some(sub) = format_turn_subagent_footer(slice.subagents, body.width) {
                        line.push_str(" · ");
                        line.push_str(&sub);
                    }
                    metadata.push(Line::styled(line, Style::default().fg(Color::DarkGray)));
                } else if let Some(sub) = format_turn_subagent_footer(slice.subagents, body.width) {
                    metadata.push(Line::styled(sub, Style::default().fg(Color::DarkGray)));
                }
                let state = slice.state;
                if matches!(state, "failed" | "cancelled" | "interrupted") {
                    metadata.push(Line::styled(
                        format!("[{state}; model context unchanged]"),
                        Style::default().fg(Color::Yellow),
                    ));
                } else if state == "succeeded"
                    && let Some(status) = slice.compaction
                {
                    metadata.push(Line::styled(
                        format!("[{}]", compaction_label(status)),
                        Style::default().fg(Color::Yellow),
                    ));
                }
                metadata.push(Line::default());
                transcript.plain(format!("turn:{turn}:saved:metadata"), metadata);
            }
        }
        let turn = current_turn;
        if let Some(prompt) = &self.active
            && !self.history.pages().iter().any(|page| {
                page.messages
                    .iter()
                    .any(|record| record.turn_id == prompt.invocation.turn_id)
            })
        {
            let label_key = format!("turn:{turn}:you:label");
            let mut header = role_label(user_label(prompt.placement), Color::Cyan, None);
            if focused_item == Some(label_key.as_str()) {
                header = header.style(Style::default().add_modifier(Modifier::REVERSED));
            }
            transcript.plain(label_key, vec![header]);
            transcript.literal(
                format!("turn:{turn}:you:body"),
                &prompt.text,
                Style::default(),
            );
            transcript.plain(format!("turn:{turn}:you:metadata"), vec![Line::default()]);
        }
        if !self.outcome.is_empty() {
            // Keep diagnostics scrollable without pushing an unfinished response out of view.
            transcript.literal(
                "outcome".into(),
                &self.outcome,
                Style::default().fg(Color::Yellow),
            );
        }
        let compacting = self.is_compacting();
        if let Some(reply) = &self.reply {
            for group in message_groups(reply.messages.iter()) {
                let key = format!("turn:{turn}:display:{}", group.index);
                render_message_group(
                    &mut transcript,
                    &key,
                    &group,
                    turn,
                    &executions,
                    &[],
                    &self.subagent_cache,
                    &self.expanded_tools,
                    focused_item,
                );
            }
            let calls = crate::performance::conversation_calls(&reply.usages);
            let mut metadata = vec![Line::styled(
                crate::performance::footer(&calls, body.width),
                Style::default().fg(Color::DarkGray),
            )];
            if let Some(status) = &reply.status {
                metadata.push(Line::styled(
                    status.clone(),
                    Style::default().fg(Color::Yellow),
                ));
            }
            metadata.push(Line::default());
            transcript.plain(format!("turn:{turn}:metadata"), metadata);
        }
        if self.shows_previews() {
            let loading = self.pending.is_some() || self.running;
            let has_preview = !self.preview.segments.is_empty();
            let executions = if self.running {
                &executions
            } else {
                &no_executions
            };
            let indicator = loading.then(|| {
                let frame = (self.animation_started.elapsed().as_millis() / 100
                    % LOADING_FRAMES.len() as u128) as usize;
                LOADING_FRAMES[frame]
            });
            let assistant_indicator = indicator.filter(|_| !compacting);
            let LiveMessages {
                messages,
                unmatched,
            } = live_messages(
                turn,
                &self.preview.segments,
                executions,
                &self.preview.subagents,
                &self.preview.subagent_order,
                &[],
                &self.subagent_cache,
            );
            let count = messages.len();
            if count == 0 && loading && !compacting {
                transcript.plain(
                    format!("turn:{turn}:assistant:label"),
                    vec![role_label("Assistant", Color::Cyan, assistant_indicator)],
                );
            }
            for (index, message) in messages.into_iter().enumerate() {
                let model = message.model_call_id;
                let key = format!("turn:{turn}:preview:{}:{model}", model.len());
                if index > 0 {
                    group_gap(&mut transcript, &key);
                }
                render_assistant(
                    &mut transcript,
                    &key,
                    message.text,
                    message.tools,
                    assistant_indicator.filter(|_| index + 1 == count),
                    &self.expanded_tools,
                    focused_item,
                );
            }
            if !unmatched.is_empty() {
                let key = format!("turn:{turn}:observed-tools");
                group_gap(&mut transcript, &key);
                transcript.plain(
                    format!("{key}:label"),
                    vec![role_label("Observed tools", Color::Cyan, None)],
                );
                render_tools(
                    &mut transcript,
                    &key,
                    unmatched,
                    &self.expanded_tools,
                    focused_item,
                );
            }
            let mut status = vec![];
            if compacting {
                let spinner = indicator.unwrap_or(LOADING_FRAMES[0]);
                status.push(Line::styled(
                    format!("{spinner} Compacting context..."),
                    Style::default().fg(Color::Yellow),
                ));
            }
            if !loading && has_preview && self.preview.incomplete {
                status.push(Line::styled(
                    "Response unfinished",
                    Style::default().fg(Color::Yellow),
                ));
            }
            if let Some(error) = &self.preview.warning {
                status.push(Line::styled(
                    format!("[Live preview unavailable: {}]", safe(&error.to_string())),
                    Style::default().fg(Color::Yellow),
                ));
            }
            transcript.plain(format!("turn:{turn}:status"), status);
        }
        if transcript.is_empty() {
            transcript.plain(
                "welcome".into(),
                vec![Line::styled(
                    "What would you like to work on?",
                    Style::default().fg(Color::DarkGray),
                )],
            );
        }
        self.scroll.set(transcript.render_images(
            frame,
            body,
            self.scroll.get(),
            !matches!(self.mode, Mode::Commands | Mode::Sessions | Mode::Models),
        ));
        drop(transcript);
        pending.render(frame, queue);
        let mut confirm_visible = false;
        if let Some(req) = self.pending_confirmations.first()
            && render_tool_confirmation_bar(
                frame,
                confirm_area,
                req,
                self.pending_confirmations.len(),
            )
            && self.mode == Mode::Input
        {
            confirm_visible = true;
            *self.visible_confirmation_id.borrow_mut() = Some(req.id.clone());
        }
        let hint = if !self.pending_confirmations.is_empty() && self.mode == Mode::Input {
            if confirm_visible {
                " [y] Approve | [n / Esc] Deny | PgUp/PgDn scroll | Ctrl+C cancel "
            } else {
                " Confirmation hidden (enlarge window) | [n / Esc] Deny | Ctrl+C cancel "
            }
        } else {
            match self.mode {
                Mode::Input if self.running && self.supports_steering => {
                    " Alt+Enter queue | Alt+S steer | Enter newline "
                }
                Mode::Input
                    if self.running || matches!(self.pending, Some(Admission::Queued(_))) =>
                {
                    " Alt+Enter queue | Enter newline "
                }
                Mode::Input => " Alt+Enter send | Enter newline | Up/Down history | Esc browse ",
                Mode::Browse => " Enter send | i edit | j/k tool | [/] msg | y copy | Space fold ",
                _ => "",
            }
        };
        let editor = Paragraph::new(input).wrap(Wrap { trim: false });
        let offset = input_lines
            .saturating_sub(input_area.height.saturating_sub(2) as usize)
            .min(u16::MAX as usize) as u16;
        frame.render_widget(
            editor.scroll((offset, 0)).block(
                Block::default()
                    .borders(Borders::TOP | Borders::BOTTOM)
                    .title(hint),
            ),
            input_area,
        );
        let hints = if self.running || self.pending.is_some() {
            "Ctrl+C cancel | Ctrl+E flow | Ctrl+P commands"
        } else if self.retained {
            "Ctrl+P recover reply | Ctrl+E flow | Ctrl+Q quit"
        } else if self.can_switch_flow && self.supports_model_selection {
            "Ctrl+P commands | Ctrl+F flows | Ctrl+L model | Ctrl+E flow | Ctrl+S chats | Ctrl+Q quit"
        } else if self.can_switch_flow {
            "Ctrl+P commands | Ctrl+F flows | Ctrl+E flow | Ctrl+S chats | Ctrl+Q quit"
        } else if self.supports_model_selection {
            "Ctrl+P commands | Ctrl+L model | Ctrl+E flow | Ctrl+S chats | Ctrl+Q quit"
        } else {
            "Ctrl+P commands | Ctrl+E flow | Ctrl+S chats | Ctrl+Q quit"
        };
        let footer_notice = if self.notice.is_empty() && compacting {
            "Compacting context..."
        } else {
            self.notice.as_str()
        };
        frame.render_widget(
            Paragraph::new(format!("{}\n{hints}", safe(footer_notice)))
                .style(Style::default().fg(Color::DarkGray)),
            footer,
        );
        let popup = if matches!(self.mode, Mode::Commands | Mode::Sessions | Mode::Models) {
            let confirm_delete_title = (self.mode == Mode::Sessions)
                .then(|| {
                    let pending_id = self.confirm_delete_session.as_deref()?;
                    let session = self.selected_session()?;
                    (session.id == pending_id).then(|| session.title.clone())
                })
                .flatten();
            let (title, rows, bottom_hint) = match self.mode {
                Mode::Commands => (
                    "Commands".to_string(),
                    self.actions()
                        .iter()
                        .map(|(_, label)| (*label).to_string())
                        .collect::<Vec<_>>(),
                    " Up/Down select | Enter open | Esc close ",
                ),
                Mode::Sessions => (
                    "Switch chat".to_string(),
                    self.session_rows(),
                    if confirm_delete_title.is_some() {
                        " d/y confirm delete | Esc/n cancel "
                    } else {
                        " Up/Down select | Enter open | d delete | Esc close "
                    },
                ),
                Mode::Models => (
                    if self.model_filter.is_empty() {
                        "Select model".to_string()
                    } else {
                        format!(
                            "Select model — {}",
                            safe(&self.model_filter).replace('\n', " ")
                        )
                    },
                    self.model_rows(),
                    " Type to filter | Up/Down select | Enter apply | Esc close ",
                ),
                _ => unreachable!(),
            };
            let row_count = rows.len();
            let confirm_extra_rows = if confirm_delete_title.is_some() { 2 } else { 0 };
            let width = area.width.saturating_sub(4).min(64);
            let height = (row_count as u16)
                .saturating_add(3)
                .saturating_add(confirm_extra_rows)
                .min(area.height.saturating_sub(2));
            let popup = Rect::new(
                area.x + area.width.saturating_sub(width) / 2,
                area.y + area.height.saturating_sub(height) / 2,
                width,
                height,
            );
            let block = Block::default()
                .borders(Borders::ALL)
                .title(title)
                .title_bottom(bottom_hint);
            let inner = block.inner(popup);
            frame.render_widget(Clear, popup);
            frame.render_widget(block, popup);
            let (list_area, confirm_area) = if confirm_delete_title.is_some() && inner.height >= 3 {
                let [list_rect, confirm_rect] =
                    Layout::vertical([Constraint::Min(1), Constraint::Length(2)]).areas(inner);
                (list_rect, Some(confirm_rect))
            } else {
                (inner, None)
            };
            let highlight_style = if confirm_delete_title.is_some() {
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            };
            let list = List::new(rows)
                .highlight_symbol("› ")
                .highlight_style(highlight_style);
            let previous_offset = self
                .mouse_layout
                .get()
                .popup
                .filter(|previous| previous.mode == self.mode)
                .map_or(0, |previous| previous.offset);
            let mut state = ListState::default()
                .with_offset(previous_offset)
                .with_selected(Some(self.selected));
            frame.render_stateful_widget(list, list_area, &mut state);
            if let (Some(confirm_rect), Some(confirm_title)) = (confirm_area, confirm_delete_title)
            {
                let max_title = usize::from(confirm_rect.width).saturating_sub(27).max(8);
                let label = truncate_inline(&confirm_title, max_title);
                let prompt = Paragraph::new(Line::styled(
                    format!("Delete \"{label}\"? Press d/y or Esc"),
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ))
                .block(
                    Block::default()
                        .borders(Borders::TOP)
                        .border_style(Style::default().fg(Color::Red)),
                );
                frame.render_widget(prompt, confirm_rect);
            }
            Some(PopupLayout {
                mode: self.mode,
                area: popup,
                list: list_area,
                offset: state.offset(),
                rows: row_count,
            })
        } else {
            None
        };
        if self.mode == Mode::Schedules {
            crate::remote::schedules_ui::render_schedules_modal(
                frame,
                area,
                &self.schedules,
                self.selected,
                self.confirm_delete_schedule.as_deref(),
                crate::remote::schedules_ui::now_unix_ms(),
                false,
                "Enter: open session · p: pause/resume · d: delete · g: refresh · Esc: close",
                self.schedules_notice.as_deref(),
            );
            self.schedules_selection
                .borrow_mut()
                .capture_and_highlight(frame);
        } else {
            self.schedules_selection.borrow_mut().clear();
        }
        self.mouse_layout.set(MouseLayout {
            editor: input_area,
            popup,
        });
    }

    fn respond_tool_confirmation(&mut self, approved: bool, controller: &ChatController) {
        let Some(req) = self.pending_confirmations.first().cloned() else {
            return;
        };
        let session_id = self
            .session
            .as_ref()
            .map(|s| s.id.as_str())
            .unwrap_or(req.invocation.session_id.as_str());
        let reason = if approved {
            "Approved by user in TUI.".to_owned()
        } else {
            "Denied by user in TUI.".to_owned()
        };
        match controller.respond_tool_confirmation(session_id, &req.id, approved, reason) {
            Ok(()) => {
                self.pending_confirmations
                    .retain(|pending| pending.id != req.id);
                self.visible_confirmation_id.borrow_mut().take();
                self.notice = if approved {
                    format!("Approved tool `{}`", safe(&req.tool_name))
                } else {
                    format!("Denied tool `{}`", safe(&req.tool_name))
                };
            }
            Err(error) => {
                self.notice = error.to_string();
            }
        }
    }

    fn render_subagent_view(&self, frame: &mut ratatui::Frame) {
        self.inspector.hide_pips();
        let area = frame.area();
        let confirm_max_height = area.height.saturating_sub(4);
        let confirm_height = self.pending_confirmations.first().map_or(0, |req| {
            tool_confirmation_bar_height(
                req,
                self.pending_confirmations.len(),
                area.width,
                confirm_max_height,
            )
        });
        let [header, body, confirm_area, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(confirm_height),
            Constraint::Length(1),
        ])
        .areas(area);

        let breadcrumb = self
            .subagent_stack
            .iter()
            .map(SubAgentFocus::label)
            .map(safe)
            .collect::<Vec<_>>()
            .join(" > ");

        let mut transcript = self.subagent_transcript.borrow_mut();
        transcript.begin(body.width);
        let no_executions = BTreeMap::new();
        let subagent_focused = self
            .subagent_focused_message
            .as_deref()
            .or(self.subagent_focused.as_deref());
        let mut header_meta = String::new();

        match self.subagent_stack.last() {
            Some(SubAgentFocus::Live { call_path_key, .. }) => {
                if let Some(run) = self.preview.subagents.get(call_path_key) {
                    let mut parts = vec![subagent_state_label(&run.state).to_owned()];
                    if let Some(model) = &run.model {
                        parts.push(safe(model));
                    }
                    if run.total_tokens > 0 {
                        parts.push(format!(
                            "{} tok",
                            format_token_count(run.total_tokens.max(0) as u64)
                        ));
                    }
                    if let Some(ms) = run.duration_ms {
                        parts.push(format_duration_ms(ms));
                    }
                    header_meta = parts.join(" · ");

                    let (staged, _) = display::stage(run.messages.clone());
                    for group in message_groups(staged.iter()) {
                        let key = format!("sub:live:{call_path_key}:{}", group.index);
                        if group.index > 0 {
                            group_gap(&mut transcript, &key);
                        }
                        match group.message {
                            DisplayMessage::Assistant { content, tools } => {
                                let tool_groups = tools.iter().map(|call| {
                                    let child_sub =
                                        self.preview.subagent_order.iter().rev().find_map(
                                            |child_key| {
                                                let child =
                                                    self.preview.subagents.get(child_key)?;
                                                (child.parent_call_path_key.as_deref()
                                                    == Some(call_path_key.as_str())
                                                    && child.parent_tool_call_id == call.id)
                                                    .then(|| ToolSubAgent::Live {
                                                        run: child,
                                                        all_runs: &self.preview.subagents,
                                                        order: &self.preview.subagent_order,
                                                    })
                                            },
                                        );
                                    ToolGroup {
                                        key: tool_key(call_path_key, &call.id),
                                        title: tool_call_label(Some(&call.name), &call.id),
                                        arguments: Some(&call.arguments),
                                        result: group.results.get(call.id.as_str()).copied(),
                                        output: None,
                                        execution: None,
                                        subagent: child_sub,
                                    }
                                });
                                render_assistant(
                                    &mut transcript,
                                    &key,
                                    Some(content),
                                    tool_groups,
                                    None,
                                    &self.subagent_expanded,
                                    subagent_focused,
                                );
                            }
                            _ => {
                                render_message_group(
                                    &mut transcript,
                                    &key,
                                    &group,
                                    call_path_key,
                                    &no_executions,
                                    &[],
                                    &self.subagent_cache,
                                    &self.subagent_expanded,
                                    subagent_focused,
                                );
                            }
                        }
                    }
                    if !run.active_text.trim().is_empty() {
                        group_gap(&mut transcript, "sub:live:streaming");
                        let label_key = "sub:live:streaming:label".to_owned();
                        let mut header = role_label("Assistant (streaming)", Color::Cyan, None);
                        if subagent_focused == Some(label_key.as_str()) {
                            header =
                                header.style(Style::default().add_modifier(Modifier::REVERSED));
                        }
                        transcript.plain(label_key, vec![header]);
                        transcript.literal(
                            "sub:live:streaming:body".into(),
                            &run.active_text,
                            Style::default(),
                        );
                    }
                    if let Some(tool) = &run.active_tool_name {
                        let mut lines = vec![role_label(
                            &format!("Active tool: {}", safe(tool)),
                            Color::Yellow,
                            None,
                        )];
                        if let Some(output) = &run.active_tool_output {
                            lines.push(Line::raw(safe(output)));
                        }
                        transcript.plain("sub:live:active-tool".into(), lines);
                    }
                    if let Some(error) = &run.error {
                        transcript.literal(
                            "sub:live:error".into(),
                            &format!("Error: {error}"),
                            Style::default().fg(Color::Red),
                        );
                    }
                }
            }
            Some(SubAgentFocus::Persisted {
                run_id, turn_id, ..
            }) => {
                let turn_runs: &[mf_chat::AgentRunSummary] = self
                    .history
                    .pages()
                    .iter()
                    .flat_map(display::Page::turns)
                    .find(|t| t.id == turn_id)
                    .map_or(&[], |t| t.subagents);
                if let Some(page) = self.subagent_cache.get(run_id) {
                    let run = &page.run;
                    let mut parts = vec![subagent_state_label(&run.state).to_owned()];
                    if let Some(model) = &run.model {
                        parts.push(safe(model));
                    }
                    if run.total_tokens > 0 {
                        parts.push(format!(
                            "{} in / {} out ({} tok)",
                            format_token_count(run.input_tokens.max(0) as u64),
                            format_token_count(run.output_tokens.max(0) as u64),
                            format_token_count(run.total_tokens.max(0) as u64),
                        ));
                    }
                    if let Some(ms) = run.duration_ms {
                        parts.push(format_duration_ms(ms));
                    }
                    header_meta = parts.join(" · ");

                    for group in message_groups(page.messages.iter().map(|r| &r.message)) {
                        let key = format!("sub:saved:{run_id}:{}", page.messages[group.index].id);
                        if group.index > 0 {
                            group_gap(&mut transcript, &key);
                        }
                        match group.message {
                            DisplayMessage::Assistant { content, tools } => {
                                let tool_groups = tools.iter().map(|call| {
                                    let child_sub = page
                                        .children
                                        .iter()
                                        .rev()
                                        .find(|child| child.parent_tool_call_id == call.id)
                                        .map(|summary| ToolSubAgent::Persisted {
                                            summary,
                                            turn_runs,
                                            cache: &self.subagent_cache,
                                        });
                                    ToolGroup {
                                        key: tool_key(run_id, &call.id),
                                        title: tool_call_label(Some(&call.name), &call.id),
                                        arguments: Some(&call.arguments),
                                        result: group.results.get(call.id.as_str()).copied(),
                                        output: None,
                                        execution: None,
                                        subagent: child_sub,
                                    }
                                });
                                render_assistant(
                                    &mut transcript,
                                    &key,
                                    Some(content),
                                    tool_groups,
                                    None,
                                    &self.subagent_expanded,
                                    subagent_focused,
                                );
                            }
                            _ => {
                                render_message_group(
                                    &mut transcript,
                                    &key,
                                    &group,
                                    run_id,
                                    &no_executions,
                                    &page.children,
                                    &self.subagent_cache,
                                    &self.subagent_expanded,
                                    subagent_focused,
                                );
                            }
                        }
                    }
                    for (idx, draft) in page.unfinished.iter().enumerate() {
                        if let Ok(body) = draft.text.load()
                            && !body.trim().is_empty()
                        {
                            transcript.literal(
                                format!("sub:saved:{run_id}:draft:{idx}"),
                                &body,
                                Style::default().fg(Color::Yellow),
                            );
                        }
                    }
                    if let Some(error) = &run.error {
                        transcript.literal(
                            format!("sub:saved:{run_id}:error"),
                            &format!("Error: {error}"),
                            Style::default().fg(Color::Red),
                        );
                    }
                } else if let Some(error) = self.subagent_cache.error(run_id) {
                    transcript.literal(
                        format!("sub:saved:{run_id}:load-error"),
                        &format!("Could not load sub-agent transcript: {error}"),
                        Style::default().fg(Color::Yellow),
                    );
                } else {
                    transcript.plain(
                        format!("sub:saved:{run_id}:loading"),
                        vec![Line::styled(
                            "Loading sub-agent transcript...",
                            Style::default().fg(Color::DarkGray),
                        )],
                    );
                }
            }
            None => {}
        }

        if transcript.is_empty() {
            transcript.plain(
                "sub:empty".into(),
                vec![Line::styled(
                    "No sub-agent transcript messages recorded.",
                    Style::default().fg(Color::DarkGray),
                )],
            );
        }

        let header_line = if header_meta.is_empty() {
            format!("Sub-agent  /  {breadcrumb}")
        } else {
            format!("Sub-agent  /  {breadcrumb}  ·  {header_meta}")
        };
        frame.render_widget(
            Paragraph::new(header_line).style(Style::default().fg(Color::Cyan)),
            header,
        );
        self.subagent_scroll.set(transcript.render_images(
            frame,
            body,
            self.subagent_scroll.get(),
            true,
        ));
        drop(transcript);
        let mut confirm_visible = false;
        if let Some(req) = self.pending_confirmations.first()
            && render_tool_confirmation_bar(
                frame,
                confirm_area,
                req,
                self.pending_confirmations.len(),
            )
        {
            confirm_visible = true;
            *self.visible_confirmation_id.borrow_mut() = Some(req.id.clone());
        }
        let subagent_footer = if !self.pending_confirmations.is_empty() {
            if confirm_visible {
                "[y] Approve | [n] Deny | Esc/Backspace back | j/k tool | PgUp/PgDn scroll"
                    .to_owned()
            } else {
                "Confirmation hidden (enlarge window) | [n] Deny | Esc/Backspace back".to_owned()
            }
        } else if self.notice.is_empty() {
            "Esc/Backspace back | j/k tool | [/] msg | y copy | Space fold | Enter/o open child"
                .to_owned()
        } else {
            format!(
                "{}  ·  Esc back | [/] msg | y copy",
                safe(&self.notice).replace('\n', " ")
            )
        };
        frame.render_widget(
            Paragraph::new(subagent_footer).style(Style::default().fg(Color::DarkGray)),
            footer,
        );
        self.mouse_layout.set(MouseLayout::default());
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{admitted, capture, preview_turn};
    use super::*;
    use crate::run::LocalRun;
    use ratatui::backend::TestBackend;
    use std::process::Command;

    fn pump(view: &mut ChatView, controller: &ChatController, ready: impl Fn(&ChatView) -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            while let Some(event) = controller.try_event() {
                view.event(event, controller);
            }
            if ready(view) {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "{}", view.notice);
            thread::sleep(Duration::from_millis(10));
        }
    }
    fn page_up_to_gap(view: &mut ChatView, controller: &ChatController) -> String {
        for _ in 0..100 {
            view.key(
                KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
                controller,
            );
            let screen = render(view, 80, 24);
            if view.transcript.borrow().history_demand.is_some() {
                return screen;
            }
        }
        panic!("scrolling never requested history");
    }

    fn read_visible_history(view: &mut ChatView, controller: &ChatController) {
        let range = view.transcript.borrow().history_demand.clone().unwrap();
        view.request_visible_history(controller);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            view.history.poll().unwrap();
            if view
                .history
                .pages()
                .iter()
                .any(|p| p.range.start <= range.start && p.range.end >= range.end)
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "missing {range:?}: {}",
                view.notice
            );
            thread::yield_now();
        }
    }

    fn assert_saved_rows_stay(before: &str, after: &str, marker: &str) {
        assert!(before.contains(marker), "{before}");
        for (y, line) in before
            .lines()
            .enumerate()
            .filter(|(_, l)| l.contains(marker))
        {
            assert_eq!(after.lines().nth(y), Some(line), "{after}");
        }
    }

    fn row_of(screen: &str, needle: &str) -> usize {
        screen
            .lines()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("{needle} missing:\n{screen}"))
    }
    fn render(view: &ChatView, width: u16, height: u16) -> String {
        render_with_pending(view, width, height, &PendingInputs::default())
    }
    fn render_with_pending(
        view: &ChatView,
        width: u16,
        height: u16,
        pending: &PendingInputs,
    ) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| view.render(frame, pending)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
    const TOOL_RESULT_BODY: &str = "**literal tool**\n![inert](tool.png)\n\u{1b}[31m";

    #[test]
    fn pending_previews_clip_terminal_cells_without_wrapping_or_interpreting_input() {
        assert_eq!(pending_line("", "a🦀e\u{301}", 4), "a🦀e\u{301}");
        assert_eq!(pending_line("", "🦀e\u{301}abcdefgh", 6), "🦀e\u{301}...");
        assert_eq!(pending_line("", "a🦀abcdefgh", 5), "a...");
        assert_eq!(pending_line("", "long", 2), "..");
        assert_eq!(pending_line("", "long", 0), "");
        assert_eq!(
            pending_line("Steering: ", "**literal**\t\x1b[31m\r\nhidden", 72),
            "Steering: **literal**    \\u{1b}[31m"
        );
    }

    #[test]
    fn pending_strip_stays_with_the_editor_when_history_scrolls_or_space_shrinks() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.outcome = (0..50)
            .map(|n| format!("Working row {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        view.editor.insert("draft");
        let id = Invocation::new("session");
        let inbox = mf_chat::SteeringInbox::new(id.clone());
        inbox
            .submit("Consider the boundary\nnot previewed".into())
            .unwrap();
        let mut next = NextTurnQueue::<Arc<str>>::new(id);
        next.enqueue(format!("Separate task {}", "x".repeat(95)).into())
            .unwrap();
        let mut pending = PendingInputs {
            steering: inbox.pending().into_iter().map(|(_, t)| t).collect(),
            next: next.pending().map(|(_, t)| Arc::clone(t)).collect(),
        };
        let check_rows = |screen: &str| {
            let steer = row_of(screen, " Steering: Consider the boundary");
            assert_eq!(row_of(screen, " Follow-up: Separate task"), steer + 1);
            assert_eq!(row_of(screen, " ↳ Alt+Down"), steer + 2);
            assert_eq!(row_of(screen, "Alt+Enter send"), steer + 3);
            assert!(!screen.contains("not previewed"));
            steer
        };
        let tail = render_with_pending(&view, 72, 24, &pending);
        assert!(tail.contains("Working row 49"));
        let index = check_rows(&tail);
        let mut terminal = Terminal::new(TestBackend::new(72, 24)).unwrap();
        terminal.draw(|frame| view.render(frame, &pending)).unwrap();
        for row in index..=index + 2 {
            assert!(
                terminal.backend().buffer()[(1, row as u16)]
                    .modifier
                    .contains(Modifier::DIM)
            );
        }
        view.scroll.set(14);
        let scrolled = render_with_pending(&view, 72, 24, &pending);
        assert!(!scrolled.contains("Working row 49"));
        assert_eq!(check_rows(&scrolled), index);
        let narrow = render_with_pending(&view, 37, 15, &pending);
        check_rows(&narrow);
        assert!(narrow.contains(" Follow-up: Separate task xxxxxxx..."));
        assert!(narrow.contains("↳ Alt+Down/Alt+Up"));
        for n in 0..6 {
            inbox.submit(format!("Other {n}")).unwrap();
        }
        let steering_entries = inbox.pending();
        pending.steering = steering_entries
            .iter()
            .map(|(_, t)| Arc::clone(t))
            .collect();
        let short = render_with_pending(&view, 72, 12, &pending);
        assert!(short.contains("Steering: Consider") && short.contains("Follow-up: Separate"));
        assert!(short.contains("↳ +6 more") && short.contains("draft"));
        assert_eq!(
            inbox.withdraw(steering_entries[0].0).as_deref(),
            Some("Consider the boundary\nnot previewed")
        );
        assert_eq!(pending.height(2), 1);
        assert_eq!(PendingInputs::default().height(18), 0);
        assert!(!render(&view, 72, 24).contains("Follow-up:"));
    }

    fn assert_grouped_tools(screen: &str, first_open: bool, second_open: bool) {
        let headers: Vec<_> = screen
            .lines()
            .filter(|line| line.contains("Tool call") || line.contains("Tool result"))
            .map(str::trim_end)
            .collect();
        let mut expected = if first_open {
            vec!["[-] Tool call lookup [first]", "Tool result (0 bytes)"]
        } else {
            vec!["[+] Tool call lookup [first]"]
        };
        let result = format!("Tool result ({} bytes)", TOOL_RESULT_BODY.len());
        if second_open {
            expected.extend(["[-] Tool call calculate [second]", result.as_str()]);
        } else {
            expected.push("[+] Tool call calculate [second]");
        }
        assert_eq!(headers, expected, "{screen}");
    }

    fn tool_result(replace: bool, failed: bool) -> mf_chat::ConversationResult {
        let mut display = serde_json::from_value::<Vec<mf_chat::ChatMessage>>(serde_json::json!([
            {"role":"assistant","content":"","tool_calls":[
                {"id":"first","name":"lookup","arguments":{"text":"**argument**","image":"![inert](tool.png)"}},
                {"id":"second","name":"calculate","arguments":[1,true,null]}
            ]},
            {"role":"tool","tool_call_id":"second","content":TOOL_RESULT_BODY},
            {"role":"tool","tool_call_id":"first","content":""},
            {"role":"assistant","content":"**Final answer**"}
        ])).unwrap();
        if failed {
            display.truncate(2);
        }
        let mut result = mf_chat::ConversationResult::append(display.clone());
        if replace {
            result.update = mf_chat::MessageUpdate::ReplaceContext {
                context_messages: vec![mf_chat::ChatMessage::User {
                    content: "PRIVATE_CONTEXT_ONLY".into(),
                    metadata: None,
                }],
                display_messages: display,
            };
        }
        if failed {
            result.status = "failed".into();
            result.error = Some("Provider failed".into());
        }
        result.usages = serde_json::from_value(serde_json::json!([
            {"call_id":"model-one","model":"fixture","timing":{"elapsed_us":1000000,"first_token_us":100000},"usage":{"output_tokens":10}},
            {"call_id":"model-two","model":"fixture","timing":{"elapsed_us":1000000,"first_token_us":100000},"usage":{"output_tokens":10}}
        ])).unwrap();
        result.validate().unwrap();
        result
    }

    fn finish(invocation: Invocation, state: CompletionState) -> ChatEvent {
        ChatEvent::Finished {
            invocation,
            resolution: Ok(ReconciledCompletion {
                state,
                diagnostics: vec![],
            }),
            status: None,
            stderr: String::new(),
            capture_error: None,
        }
    }

    #[test]
    fn interleaved_live_messages_match_settled_tool_spacing_and_focus_order() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        view.running = true;
        let (_dir, db, invocation) = preview_turn();
        view.latest_invocation = Some(invocation.clone());
        let mut preview = capture(&db, &invocation);
        let text = |model: &str, text: &str| -> mf_chat::PreviewDelta {
            mf_chat::TextDelta {
                text: text.into(),
                model_call_id: model.into(),
            }
            .into()
        };
        let tool = |model: &str, index, id: &str| -> mf_chat::PreviewDelta {
            mf_chat::ToolCallDelta {
                model_call_id: model.into(),
                index,
                arguments: "{}".into(),
                id: Some(id.into()),
                name: Some("lookup".into()),
            }
            .into()
        };
        for delta in [
            tool("z", 0, "one"),
            text("a", "Next step"),
            tool("a", 0, "three"),
            tool("z", 1, "two"),
            text("z", "Checking"),
            text("final", "Final answer"),
        ] {
            preview
                .apply(mf_chat::PreviewEvent {
                    invocation: invocation.clone(),
                    delta,
                })
                .unwrap();
        }
        view.preview = preview.frame;
        let layout = [
            "Assistant",
            "Checking",
            "[+] Tool call lookup [one]",
            "",
            "[+] Tool call lookup [two]",
            "",
            "Assistant",
            "Next step",
            "[+] Tool call lookup [three]",
            "",
            "Assistant",
            "Final answer",
        ];
        let expected_keys = ["one", "two", "three"].map(|id| tool_key(&invocation.turn_id, id));
        let assert_layout = |screen: &str| {
            let first = row_of(screen, "Assistant");
            let last = row_of(screen, "Final answer");
            let lines: Vec<_> = screen
                .lines()
                .skip(first)
                .take(last + 1 - first)
                .map(|line| line.trim_end().trim_end_matches(LOADING_FRAMES).trim_end())
                .collect();
            assert_eq!(lines, layout, "{screen}");
        };
        let live = render(&view, 100, 30);
        assert_layout(&live);
        assert_eq!(live.matches(LOADING_FRAMES).count(), 1);
        assert!(
            live.lines()
                .nth(row_of(&live, "Final answer") - 1)
                .unwrap()
                .contains(LOADING_FRAMES)
        );
        assert_eq!(view.tool_keys(), expected_keys);

        let result = mf_chat::ConversationResult::append(serde_json::from_value(serde_json::json!([
            {"role":"assistant","content":"Checking","tool_calls":[
                {"id":"one","name":"lookup","arguments":{}},
                {"id":"two","name":"lookup","arguments":{}}
            ]},
            {"role":"tool","tool_call_id":"two","content":"second result"},
            {"role":"tool","tool_call_id":"one","content":"first result"},
            {"role":"assistant","content":"Next step","tool_calls":[{"id":"three","name":"lookup","arguments":{}}]},
            {"role":"tool","tool_call_id":"three","content":"third result"},
            {"role":"assistant","content":"Final answer"}
        ])).unwrap());
        result.validate().unwrap();
        view.running = false;
        view.present_result(result, true, None);
        let settled = render(&view, 100, 30);
        assert_layout(&settled);
        assert!(!settled.contains(LOADING_FRAMES));
        assert_eq!(view.tool_keys(), expected_keys);
    }

    #[test]
    fn many_key_deltas_keep_their_full_text_and_scroll_anchor_after_late_identity() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let (_dir, db, invocation) = preview_turn();
        let delta = |arguments: String, id: Option<String>| mf_chat::PreviewEvent {
            invocation: invocation.clone(),
            delta: mf_chat::ToolCallDelta {
                model_call_id: "model".into(),
                index: 0,
                arguments,
                id,
                name: None,
            }
            .into(),
        };
        let mut anonymous = capture(&db, &invocation);
        anonymous.apply(delta("{\n".into(), None)).unwrap();
        for index in 0..420 {
            anonymous
                .apply(delta(
                    format!("  \"key_{index:04}\": \"value_{index:04}\",\n"),
                    None,
                ))
                .unwrap();
        }
        anonymous
            .apply(delta("  \"last\": true\n}".into(), None))
            .unwrap();
        let retained = anonymous.segments[0].text.load().unwrap();
        assert!(retained.starts_with("{\n  \"key_0000\""));
        assert!(retained.contains("key_0419") && retained.ends_with("  \"last\": true\n}"));
        let first_frame = anonymous.frame.clone();
        anonymous
            .apply(delta(String::new(), Some("known".into())))
            .unwrap();
        let turn = &invocation.turn_id;
        let old = preview_tool_key(turn, "model", 0);
        let new = tool_key(turn, "known");
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        view.running = true;
        view.latest_invocation = Some(invocation.clone());
        view.preview = first_frame;
        view.expanded_tools.insert(old.clone());
        render(&view, 100, 22);
        assert!(view.transcript.get_mut().focus(&format!("{old}:arguments")));
        view.scroll.set(1);
        view.replace_preview(anonymous.frame.clone());
        let screen = render(&view, 100, 22);
        assert!(
            screen.lines().nth(2).unwrap().contains("key_0000"),
            "{screen}"
        );
        assert_eq!(view.expanded_tools, BTreeSet::from([new.clone()]));
        view.focused_tool = Some(new.clone());
        view.toggle_tool();
        anonymous
            .apply(delta("\nstream-tail".into(), None))
            .unwrap();
        view.replace_preview(anonymous.frame);
        assert!(!view.expanded_tools.contains(&new));
        assert!(!render(&view, 100, 22).contains("stream-tail"));
        view.toggle_tool();
        view.scroll.set(0);
        assert!(render(&view, 100, 22).contains("stream-tail"));
    }

    #[test]
    fn long_tool_arguments_render_in_full_and_replay_canonical_values_from_sqlite() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let session = controller
            .test_db()
            .create_session("default", None, None)
            .unwrap();
        let begun = controller
            .test_db()
            .begin_turn(
                &session.id,
                "Long arguments",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: None,
                },
                None,
            )
            .unwrap();
        view.event(
            ChatEvent::Submitted {
                session: session.clone(),
                invocation: begun.invocation.clone(),
                prompt: "Long arguments".into(),
            },
            &controller,
        );
        let key = tool_key(&begun.invocation.turn_id, "long");
        let mut preview = capture(controller.test_db(), &begun.invocation);
        for (index, arguments) in [
            "{\"query\":\"OLD_PREFIX",
            &"b".repeat(9000),
            "\",\"latest\":\"live-tail\"}",
        ]
        .into_iter()
        .enumerate()
        {
            preview
                .apply(mf_chat::PreviewEvent {
                    invocation: begun.invocation.clone(),
                    delta: mf_chat::ToolCallDelta {
                        model_call_id: "model".into(),
                        index: 0,
                        arguments: arguments.into(),
                        id: (index == 0).then(|| "long".into()),
                        name: (index == 0).then(|| "search".into()),
                    }
                    .into(),
                })
                .unwrap();
        }
        view.event(
            ChatEvent::Preview {
                invocation: begun.invocation.clone(),
                preview: preview.frame,
            },
            &controller,
        );
        assert_eq!(view.expanded_tools, BTreeSet::from([key.clone()]));
        let live = render(&view, 240, 100);
        assert!(live.contains("[-] Tool call search [long]"));
        assert!(live.contains("OLD_PREFIX") && live.contains("live-tail"));

        let canonical = serde_json::json!({
            "query": "c".repeat(9000),
            "z_latest": "persisted-tail"
        });
        let result = mf_chat::ConversationResult::append(
            serde_json::from_value(serde_json::json!([
                {"role":"assistant","content":"","tool_calls":[{
                    "id":"long","name":"search","arguments":canonical
                }]},
                {"role":"tool","tool_call_id":"long","content":"done"},
                {"role":"assistant","content":"Finished"}
            ]))
            .unwrap(),
        );
        result.validate().unwrap();
        let completion = controller
            .test_db()
            .complete_turn(begun.invocation.clone(), result)
            .unwrap();
        view.event(
            finish(
                begun.invocation.clone(),
                CompletionState::Committed(completion),
            ),
            &controller,
        );
        let saved = render(&view, 240, 70);
        assert!(saved.contains("[+] Tool call search [long]"), "{saved}");
        assert!(!saved.contains("live-tail") && !saved.contains("persisted-tail"));
        view.mode = Mode::Browse;
        view.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &controller);
        view.key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            &controller,
        );
        let full = render(&view, 240, 100);
        assert!(full.contains("persisted-tail") && full.contains("Finished"));
        assert!(!full.contains("live-tail"));
        assert!(!full.contains("truncated") && !full.contains("older deltas omitted"));
        controller.close().unwrap();

        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        view.switch(Some(session.clone()));
        let controller = ChatController::open(launch).unwrap();
        let page = controller
            .test_db()
            .display_page(&session.id, 50, None)
            .unwrap();
        let source = page
            .messages
            .iter()
            .find_map(|record| match &record.message {
                DisplayMessage::Assistant { tools, .. } => {
                    tools.first().map(|tool| tool.arguments.load().unwrap())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&source).unwrap(),
            canonical
        );
        let mut document = crate::markdown::Document::default();
        document.json(&source);
        let rows = (0..document.layout(240))
            .map(|row| document.row(row).unwrap().1.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rows.contains("\"query\"") && rows.matches('c').count() == 9000);
        assert!(rows.contains("persisted-tail") && !rows.contains("older deltas omitted"));
        view.event(
            ChatEvent::Loaded {
                session: controller.test_db().session(&session.id).unwrap(),
                page,
                context_tokens: None,
            },
            &controller,
        );
        let loaded = render(&view, 240, 100);
        assert!(loaded.contains("[+] Tool call search [long]"));
        assert!(!loaded.contains("live-tail") && !loaded.contains("persisted-tail"));
        view.mode = Mode::Browse;
        view.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &controller);
        view.key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            &controller,
        );
        let full = render(&view, 240, 100);
        assert!(full.contains("persisted-tail") && full.contains("Finished"));
        assert!(!full.contains("live-tail"));
        assert!(!full.contains("truncated") && !full.contains("older deltas omitted"));
        controller.close().unwrap();
    }

    #[test]
    fn full_display_replaces_previews_and_survives_pending_reload_then_save() {
        for replace in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let launch = super::super::tests::launch(root.path());
            let mut view = ChatView::new(launch.runner.description()).unwrap();
            view.show_execution = false;
            let controller = ChatController::open(launch).unwrap();
            let session = controller
                .test_db()
                .create_session("default", None, None)
                .unwrap();
            let begun = controller
                .test_db()
                .begin_turn(
                    &session.id,
                    "Original question",
                    mf_chat::ModelIdentity {
                        profile: "default".into(),
                        model: None,
                    },
                    None,
                )
                .unwrap();
            view.event(
                ChatEvent::Submitted {
                    session: session.clone(),
                    invocation: begun.invocation.clone(),
                    prompt: "Original question".into(),
                },
                &controller,
            );
            let mut preview = capture(controller.test_db(), &begun.invocation);
            preview
                .apply(mf_chat::PreviewEvent {
                    invocation: begun.invocation.clone(),
                    delta: mf_chat::TextDelta {
                        text: "provisional only".into(),
                        model_call_id: "preview".into(),
                    }
                    .into(),
                })
                .unwrap();
            view.mode = Mode::Browse;
            for (step, (arguments, label, hint)) in [
                ("{ \"query\": ", "Tool call [index 0]", false),
                ("", "Tool call lookup [first]", true),
                (
                    "\"**preview argument**\" }",
                    "Tool call lookup [first]",
                    false,
                ),
            ]
            .into_iter()
            .enumerate()
            {
                preview
                    .apply(mf_chat::PreviewEvent {
                        invocation: begun.invocation.clone(),
                        delta: mf_chat::ToolCallDelta {
                            model_call_id: "preview".into(),
                            index: 0,
                            arguments: arguments.into(),
                            id: hint.then(|| "first".into()),
                            name: hint.then(|| "lookup".into()),
                        }
                        .into(),
                    })
                    .unwrap();
                view.event(
                    ChatEvent::Preview {
                        invocation: begun.invocation.clone(),
                        preview: preview.frame.clone(),
                    },
                    &controller,
                );
                if step == 0 {
                    let expanded = render(&view, 140, 70);
                    assert!(
                        expanded.contains("[-] Tool call [index 0]") && expanded.contains("query")
                    );
                }
                let screen = render(&view, 140, 70);
                assert_eq!(screen.matches("Tool call").count(), 1);
                assert!(
                    screen.contains(&format!("[-] {label}")) && screen.contains("{ \"query\":"),
                    "{screen}"
                );
                assert_eq!(screen.contains("**preview argument**"), step == 2);
                assert!(!screen.contains("Tool result") && !screen.contains("[Running]"));
            }
            let first = tool_key(&begun.invocation.turn_id, "first");
            let second = tool_key(&begun.invocation.turn_id, "second");
            assert_eq!(view.expanded_tools, BTreeSet::from([first.clone()]));
            let result = tool_result(replace, false);
            view.event(
                finish(
                    begun.invocation.clone(),
                    CompletionState::Uncommitted(UncommittedCompletion {
                        database_path: controller.test_db().path().to_owned(),
                        completion: mf_chat::Completion {
                            invocation: begun.invocation.clone(),
                            result: result.clone(),
                        },
                    }),
                ),
                &controller,
            );
            let settled = render(&view, 140, 70);
            assert_grouped_tools(&settled, false, false);
            assert!(
                !settled.contains("**argument**")
                    && !settled.contains("**preview argument**")
                    && !settled.contains("**literal tool**")
            );
            let toggle = KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL);
            view.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &controller);
            view.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &controller);
            view.key(toggle, &controller);
            let settled = render(&view, 140, 70);
            assert_grouped_tools(&settled, true, false);
            assert!(settled.contains("**argument**") && !settled.contains("**preview argument**"));
            assert_eq!(view.tool_keys(), [first.clone(), second.clone()]);
            for (key, expected) in [
                (KeyCode::Char('j'), &second),
                (KeyCode::Char('k'), &first),
                (KeyCode::BackTab, &second),
                (KeyCode::Tab, &first),
                (KeyCode::Char('j'), &second),
            ] {
                view.key(KeyEvent::new(key, KeyModifiers::NONE), &controller);
                assert_eq!(view.focused_tool.as_ref(), Some(expected));
            }
            view.key(toggle, &controller);
            assert!(render(&view, 140, 70).contains("**literal tool**"));
            view.key(toggle, &controller);
            assert!(!render(&view, 140, 70).contains("**literal tool**"));
            view.key(toggle, &controller);
            for reload in [false, true] {
                if reload {
                    let page = controller
                        .test_db()
                        .display_page(&session.id, 50, None)
                        .unwrap();
                    view.event(
                        ChatEvent::Loaded {
                            session: session.clone(),
                            page,
                            context_tokens: None,
                        },
                        &controller,
                    );
                }
                let screen = render(&view, 140, 70);
                assert_eq!(screen.matches("Original question").count(), 1, "{screen}");
                assert_eq!(screen.matches("Assistant").count(), 2, "{screen}");
                assert_grouped_tools(&screen, true, true);
                assert!(screen.contains("**argument**") && screen.contains("**literal tool**"));
                assert!(screen.contains("![inert](tool.png)"));
                assert!(screen.contains("\\u{1b}[31m"));
                assert!(screen.contains("Final answer") && !screen.contains("**Final answer**"));
                assert!(
                    !screen.contains("provisional only")
                        && !screen.contains("PRIVATE_CONTEXT_ONLY")
                );
                assert_eq!(screen.matches("FTT").count(), 1);
                assert!(screen.contains("[not saved]"));
                assert_eq!(screen.contains("replacement pending"), replace);
                assert!(
                    view.retained
                        && view
                            .actions()
                            .iter()
                            .any(|(action, _)| *action == Action::Save)
                );
                assert_eq!(
                    controller
                        .test_db()
                        .model_context(&session.id)
                        .unwrap()
                        .revision,
                    0
                );
            }
            let completion = controller
                .test_db()
                .complete_turn(begun.invocation.clone(), result)
                .unwrap();
            view.event(
                finish(
                    begun.invocation.clone(),
                    CompletionState::Committed(completion),
                ),
                &controller,
            );
            let saved = render(&view, 140, 70);
            assert!(!saved.contains("[not saved]"));
            assert!(!saved.contains("PRIVATE_CONTEXT_ONLY"));
            let page = controller
                .test_db()
                .display_page(&session.id, 50, None)
                .unwrap();
            view.event(
                ChatEvent::Loaded {
                    session: controller.test_db().session(&session.id).unwrap(),
                    page,
                    context_tokens: None,
                },
                &controller,
            );
            let loaded = render(&view, 140, 70);
            assert_grouped_tools(&loaded, true, true);
            assert_eq!(view.tool_keys(), [first, second]);
            assert_eq!(loaded.matches("Assistant").count(), 2);
            assert_eq!(loaded.matches("FTT").count(), 1);
            assert!(!loaded.contains("PRIVATE_CONTEXT_ONLY"));
            assert!(view.reply.is_none());
            assert_eq!(
                controller
                    .test_db()
                    .usage(Default::default())
                    .unwrap()
                    .overall
                    .attempted_calls,
                2
            );
            controller.close().unwrap();
        }
    }

    #[test]
    fn failed_partial_display_is_visible_before_and_after_audit_save() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let session = controller
            .test_db()
            .create_session("default", None, None)
            .unwrap();
        let begun = controller
            .test_db()
            .begin_turn(
                &session.id,
                "Question",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: None,
                },
                None,
            )
            .unwrap();
        view.event(
            ChatEvent::Submitted {
                session: session.clone(),
                invocation: begun.invocation.clone(),
                prompt: "Question".into(),
            },
            &controller,
        );
        let result = tool_result(true, true);
        view.event(
            finish(
                begun.invocation.clone(),
                CompletionState::Uncommitted(UncommittedCompletion {
                    database_path: controller.test_db().path().to_owned(),
                    completion: mf_chat::Completion {
                        invocation: begun.invocation.clone(),
                        result: result.clone(),
                    },
                }),
            ),
            &controller,
        );
        let screen = render(&view, 120, 55);
        assert_grouped_tools(&screen, false, false);
        assert_eq!(
            view.tool_keys().len(),
            2,
            "retain the call whose result was missing"
        );
        assert!(screen.contains("[failed]") && screen.contains("[not saved]"));
        assert!(screen.contains("Model context unchanged"));
        assert!(!screen.contains("replacement pending"));
        assert!(!screen.contains("PRIVATE_CONTEXT_ONLY"));
        let completion = controller
            .test_db()
            .complete_turn(begun.invocation.clone(), result)
            .unwrap();
        view.event(
            finish(begun.invocation, CompletionState::Committed(completion)),
            &controller,
        );
        assert!(view.notice.contains("Failed result saved"));
        let page = controller
            .test_db()
            .display_page(&session.id, 50, None)
            .unwrap();
        view.event(
            ChatEvent::Loaded {
                session,
                page,
                context_tokens: None,
            },
            &controller,
        );
        let screen = render(&view, 120, 55);
        assert_grouped_tools(&screen, false, false);
        assert!(screen.contains("[failed"));
        assert!(screen.contains("Provider failed"));
        assert!(!screen.contains("not saved"));
        assert_eq!(
            controller
                .test_db()
                .model_context(&view.session.as_ref().unwrap().id)
                .unwrap()
                .revision,
            0
        );
        controller.close().unwrap();
    }

    #[test]
    fn pages_inside_a_tool_exchange_keep_ids_and_one_turn_summary() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let session = controller
            .test_db()
            .create_session("default", None, None)
            .unwrap();
        let begun = controller
            .test_db()
            .begin_turn(
                &session.id,
                "Question",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: None,
                },
                None,
            )
            .unwrap();
        controller
            .test_db()
            .complete_turn(begun.invocation, tool_result(true, false))
            .unwrap();
        view.switch(Some(session.clone()));
        let page = controller
            .test_db()
            .display_page(&session.id, 2, Some(1))
            .unwrap();
        let [second, first] = page.messages.as_slice() else {
            panic!("expected two results on a page without their calls");
        };
        assert!(matches!(
            &second.message,
            DisplayMessage::ToolResult { id, .. } if id == "second"
        ));
        assert!(matches!(
            &first.message,
            DisplayMessage::ToolResult { id, .. } if id == "first"
        ));
        view.event(
            ChatEvent::Loaded {
                session: session.clone(),
                page,
                context_tokens: None,
            },
            &controller,
        );
        let collapsed = render(&view, 120, 35);
        assert!(collapsed.contains("[+] Tool result [second]"));
        assert!(collapsed.contains("[+] Tool result [first] (0 bytes)"));
        assert!(!collapsed.contains("**literal tool**"));
        view.mode = Mode::Browse;
        view.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &controller);
        view.key(
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            &controller,
        );
        let screen = render(&view, 120, 35);
        assert_eq!(screen.matches("Tool result").count(), 2);
        assert!(screen.contains("[-] Tool result [second]"));
        assert!(screen.contains("[+] Tool result [first] (0 bytes)"));
        assert!(!screen.contains("lookup") && !screen.contains("calculate"));
        assert!(!screen.contains("Assistant") && !screen.lines().any(|line| line.trim() == "You"));
        assert!(screen.contains("**literal tool**") && screen.contains("![inert](tool.png)"));
        // The turn's final record (sequence 4) is still unloaded, so no premature footer appears.
        assert_eq!(screen.matches("FTT").count(), 0);
        let tail = controller
            .test_db()
            .display_range(&session.id, 4..5)
            .unwrap();
        view.event(
            ChatEvent::Loaded {
                session: session.clone(),
                page: tail,
                context_tokens: None,
            },
            &controller,
        );
        let screen = render(&view, 120, 50);
        assert!(screen.contains("[-] Tool result [second]"));
        assert_eq!(screen.matches("FTT").count(), 1);
        let prefix = controller
            .test_db()
            .display_range(&session.id, 0..2)
            .unwrap();
        view.event(
            ChatEvent::Loaded {
                session: session.clone(),
                page: prefix,
                context_tokens: None,
            },
            &controller,
        );
        let screen = render(&view, 120, 70);
        assert_grouped_tools(&screen, false, true);
        assert_eq!(screen.matches("FTT").count(), 1);
        assert!(!screen.contains("PRIVATE_CONTEXT_ONLY"));
        view.switch(Some(session.clone()));
        let middle = controller
            .test_db()
            .display_page(&session.id, 2, Some(0))
            .unwrap();
        view.event(
            ChatEvent::Loaded {
                session: session.clone(),
                page: middle,
                context_tokens: None,
            },
            &controller,
        );
        let screen = render(&view, 120, 35);
        assert_eq!(screen.matches("FTT").count(), 0);
        let rest = controller
            .test_db()
            .display_range(&session.id, 3..5)
            .unwrap();
        view.event(
            ChatEvent::Loaded {
                session,
                page: rest,
                context_tokens: None,
            },
            &controller,
        );
        let screen = render(&view, 120, 70);
        assert_grouped_tools(&screen, false, false);
        assert_eq!(screen.matches("FTT").count(), 1);
        assert_eq!(
            controller
                .test_db()
                .usage(Default::default())
                .unwrap()
                .overall
                .attempted_calls,
            2
        );
        controller.close().unwrap();
    }

    #[test]
    fn fold_marker_is_on_the_first_row_even_when_the_result_id_wraps() {
        let id = "call_1234567890123456789012345678901234567890";
        let key = tool_key("turn", id);
        let mut terminal = Terminal::new(TestBackend::new(16, 1)).unwrap();
        let mut transcript = super::super::transcript::Transcript::default();
        let mut expanded = BTreeSet::new();
        let (messages, warning) = display::stage(vec![mf_chat::ChatMessage::ToolResult {
            tool_call_id: id.into(),
            content: TOOL_RESULT_BODY.into(),
            metadata: None,
        }]);
        assert!(warning.is_none());
        let text = messages[0].content();
        for prefix in ["[+] Tool result", "[-] Tool result"] {
            transcript.begin(16);
            ToolGroup::standalone_result("turn", id, (text, TOOL_RESULT_BODY.len()), None).render(
                &mut transcript,
                &expanded,
                Some(&key),
            );
            assert!(transcript.focus(&key));
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    transcript.render_images(frame, area, 1, false);
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let row: String = (0..16).map(|x| buffer[(x, 0)].symbol()).collect();
            assert_eq!(row.trim_end(), prefix);
            assert!(buffer[(0, 0)].modifier.contains(Modifier::REVERSED));
            expanded.insert(key.clone());
        }
    }

    #[test]
    fn loading_an_admitted_user_keeps_subsequent_previews_without_duplicate_submission() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let session = controller
            .test_db()
            .create_session("default", None, None)
            .unwrap();
        let begun = controller
            .test_db()
            .begin_turn(
                &session.id,
                "Original question",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: None,
                },
                None,
            )
            .unwrap();
        view.event(
            ChatEvent::Submitted {
                session: session.clone(),
                invocation: begun.invocation.clone(),
                prompt: "Original question".into(),
            },
            &controller,
        );
        let page = controller
            .test_db()
            .display_page(&session.id, 50, None)
            .unwrap();
        view.event(
            ChatEvent::Loaded {
                session,
                page,
                context_tokens: None,
            },
            &controller,
        );
        let mut preview = capture(controller.test_db(), &begun.invocation);
        preview
            .apply(mf_chat::PreviewEvent {
                invocation: begun.invocation.clone(),
                delta: mf_chat::TextDelta {
                    text: "Later preview".into(),
                    model_call_id: "preview".into(),
                }
                .into(),
            })
            .unwrap();
        view.event(
            ChatEvent::Preview {
                invocation: begun.invocation,
                preview: preview.frame,
            },
            &controller,
        );
        let screen = render(&view, 100, 25);
        assert_eq!(screen.matches("Original question").count(), 1);
        assert!(screen.contains("Later preview"));
        assert!(view.running && view.active.is_some());
        controller.close().unwrap();
    }

    #[test]
    fn failed_empty_display_has_no_invented_assistant_or_published_context() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let result = mf_chat::ConversationResult {
            status: "failed".into(),
            error: Some("No messages produced".into()),
            ..Default::default()
        };
        let invocation = Invocation::new("session");
        result.validate().unwrap();
        view.event(
            finish(
                invocation.clone(),
                CompletionState::Uncommitted(UncommittedCompletion {
                    database_path: controller.test_db().path().to_owned(),
                    completion: mf_chat::Completion { invocation, result },
                }),
            ),
            &controller,
        );
        let screen = render(&view, 100, 25);
        assert!(!screen.contains("Assistant"));
        assert!(screen.contains("[failed]") && screen.contains("No messages produced"));
        assert!(!screen.contains("pending"));
        assert!(view.retained);
        controller.close().unwrap();
    }

    #[test]
    fn replacing_context_keeps_prior_display_and_accounting_on_reload() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let session = controller
            .test_db()
            .create_session("default", None, None)
            .unwrap();
        let identity = || mf_chat::ModelIdentity {
            profile: "default".into(),
            model: None,
        };
        let first = controller
            .test_db()
            .begin_turn(&session.id, "Previous question", identity(), None)
            .unwrap();
        controller
            .test_db()
            .complete_turn(
                first.invocation,
                mf_chat::ConversationResult::assistant("Previous answer"),
            )
            .unwrap();
        view.switch(Some(session.clone()));
        let page = controller
            .test_db()
            .display_page(&session.id, 50, None)
            .unwrap();
        view.event(
            ChatEvent::Loaded {
                session: session.clone(),
                page,
                context_tokens: None,
            },
            &controller,
        );
        let next = controller
            .test_db()
            .begin_turn(&session.id, "Current question", identity(), None)
            .unwrap();
        view.event(
            ChatEvent::Submitted {
                session: session.clone(),
                invocation: next.invocation.clone(),
                prompt: "Current question".into(),
            },
            &controller,
        );
        let completion = controller
            .test_db()
            .complete_turn(next.invocation.clone(), tool_result(true, false))
            .unwrap();
        view.event(
            finish(next.invocation, CompletionState::Committed(completion)),
            &controller,
        );
        for reload in [false, true] {
            if reload {
                let page = controller
                    .test_db()
                    .display_page(&session.id, 50, None)
                    .unwrap();
                view.event(
                    ChatEvent::Loaded {
                        session: controller.test_db().session(&session.id).unwrap(),
                        page,
                        context_tokens: None,
                    },
                    &controller,
                );
            }
            let screen = render(&view, 140, 80);
            for text in [
                "Previous question",
                "Previous answer",
                "Current question",
                "Final answer",
            ] {
                assert_eq!(screen.matches(text).count(), 1, "{screen}");
            }
            assert_eq!(screen.matches("FTT").count(), 2);
            assert!(!screen.contains("PRIVATE_CONTEXT_ONLY"));
        }
        assert_eq!(
            controller
                .test_db()
                .model_context(&session.id)
                .unwrap()
                .messages
                .len(),
            1
        );
        assert_eq!(
            controller
                .test_db()
                .usage(Default::default())
                .unwrap()
                .overall
                .attempted_calls,
            2
        );
        controller.close().unwrap();
    }

    #[test]
    fn metrics_follow_saved_unsaved_and_reloaded_replies() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let session = controller
            .test_db()
            .create_session("default", None, None)
            .unwrap();
        let begun = controller
            .test_db()
            .begin_turn(
                &session.id,
                "question",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: None,
                },
                None,
            )
            .unwrap();
        let calls: Vec<mf_chat::CallUsage> = serde_json::from_value(serde_json::json!([
            {"call_id":"answer", "model":"fixture", "timing":{"elapsed_us":2000000,"first_token_us":500000},"usage":{"output_tokens":100}},
            {"call_id":"title", "model":"fixture", "timing":{"elapsed_us":10000,"first_token_us":1000},"usage":{"output_tokens":100},"attribution":{"purpose":"title"}}
        ])).unwrap();
        let response = mf_chat::ConversationResult {
            update: mf_chat::ConversationResult::assistant("canonical answer").update,
            usages: calls,
            ..Default::default()
        };
        view.session = Some(session.clone());
        view.event(
            ChatEvent::Finished {
                invocation: begun.invocation.clone(),
                resolution: Ok(ReconciledCompletion {
                    state: CompletionState::Uncommitted(mf_chat::UncommittedCompletion {
                        completion: mf_chat::Completion {
                            invocation: begun.invocation.clone(),
                            result: response.clone(),
                        },
                        database_path: controller.test_db().path().to_owned(),
                    }),
                    diagnostics: vec![],
                }),
                status: None,
                stderr: String::new(),
                capture_error: None,
            },
            &controller,
        );
        let text = render(&view, 100, 30);
        assert!(text.contains("[not saved]"));
        assert!(text.contains("FTT 500ms · Gen 66.7 | E2E 50.0 tok/s"));
        assert!(!text.contains("Avg FTT"));
        let completion = controller
            .test_db()
            .complete_turn(begun.invocation.clone(), response)
            .unwrap();
        view.event(
            ChatEvent::Finished {
                invocation: begun.invocation,
                resolution: Ok(ReconciledCompletion {
                    state: CompletionState::Committed(completion),
                    diagnostics: vec![],
                }),
                status: None,
                stderr: String::new(),
                capture_error: None,
            },
            &controller,
        );
        assert!(render(&view, 100, 30).contains("FTT 500ms · Gen 66.7 | E2E 50.0 tok/s"));
        let page = controller
            .test_db()
            .display_page(&session.id, 50, None)
            .unwrap();
        view.event(
            ChatEvent::Loaded {
                session,
                page,
                context_tokens: None,
            },
            &controller,
        );
        assert!(view.reply.is_none());
        let text = render(&view, 100, 30);
        assert_eq!(text.matches("FTT 500ms").count(), 1);
        assert!(text.contains("E2E 50.0 tok/s"));
        assert!(!render(&view, 45, 30).contains("E2E"));
        controller.close().unwrap();
    }

    #[test]
    fn editing_keeps_plain_letters_out_of_global_shortcuts() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();
        for character in ['e', 'j', 'k'] {
            view.key(
                KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE),
                &controller,
            );
        }
        assert_eq!(view.editor.text, "ejk");
        assert!(view.focused_tool.is_none());
        controller.close().unwrap();
    }

    #[test]
    fn execution_panel_adapts_to_resizing_and_preserves_the_editor() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.editor.insert("Draft for the next turn");
        assert!(!render(&view, 180, 40).contains("Flow execution"));
        view.pending = Some(Admission::Retry);
        assert!(render(&view, 180, 40).contains("Flow: Starting..."));
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 0.1 && printf '%s\\n' '{}'"]);
        let mut run = LocalRun::start(
            command,
            launch.runner.description().clone(),
            mf_telemetry::identity::RunId::new(),
            1024,
        )
        .unwrap();
        view.observation = Some(run.observation());
        for (width, height, side_by_side) in [(180, 40, true), (80, 32, false)] {
            let text = render(&view, width, height);
            let rows: Vec<_> = text.lines().collect();
            let panel = rows
                .iter()
                .position(|row| row.contains("Flow execution"))
                .unwrap();
            let chat = rows
                .iter()
                .position(|row| row.contains("Assistant"))
                .unwrap();
            assert_eq!(panel == chat, side_by_side, "{text}");
            assert!(text.contains(LOADING_FRAMES), "{text}");
            assert!(text.contains("Flow: Running"), "{text}");
            assert!(text.contains("start"), "{text}");
            assert!(text.contains("Delivery: Collecting"), "{text}");
            assert!(text.contains("Draft for the next turn"), "{text}");
        }
        let compact = render(&view, 60, 18);
        assert!(compact.contains("Flow: Running"), "{compact}");
        assert!(!compact.contains("Flow execution"), "{compact}");
        assert!(compact.contains("Draft for the next turn"), "{compact}");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while run.poll().unwrap().is_none() {
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        view.pending = None;
        let finished = render(&view, 180, 40);
        assert!(finished.contains("Flow: Exited 0"), "{finished}");
        assert!(finished.contains("UnverifiedTail"), "{finished}");
        for (width, height) in [(1, 1), (20, 6), (180, 10)] {
            render(&view, width, height);
        }
        view.switch(None);
        assert!(!render(&view, 180, 40).contains("Flow execution"));
    }

    #[test]
    fn output_without_argument_previews_replaces_its_own_folded_tool_body() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let (_dir, db, invocation) = preview_turn();
        let mut preview = capture(&db, &invocation);
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        view.running = true;
        view.latest_invocation = Some(invocation.clone());
        let update = |value: &str| mf_chat::PreviewEvent {
            invocation: invocation.clone(),
            delta: mf_chat::PreviewDelta::ToolOutput {
                delta: mf_chat::ToolOutputUpdate {
                    context: mf_chat::ToolOutputContext {
                        model_call_id: "model".into(),
                        tool_call_id: "known".into(),
                        name: "bash".into(),
                    },
                    value: value.into(),
                },
            },
        };
        preview.apply(update("first sample")).unwrap();
        view.replace_preview(preview.frame.clone());
        let screen = render(&view, 100, 26);
        assert!(
            screen.contains("[-] Tool call bash [known]") && screen.contains("first sample"),
            "{screen}"
        );
        view.focused_tool = Some(tool_key(&invocation.turn_id, "known"));
        view.toggle_tool();
        preview.apply(update("newer sample")).unwrap();
        view.replace_preview(preview.frame);
        assert!(!render(&view, 100, 26).contains("sample"));
        view.toggle_tool();
        let screen = render(&view, 100, 26);
        assert!(screen.contains("newer sample") && !screen.contains("first sample"));
        assert!(!screen.contains("Tool result"));
    }

    #[test]
    fn parallel_previews_do_not_share_folds_or_status_on_conflicting_id_hints() {
        let (_dir, db, invocation) = preview_turn();
        let turn = &invocation.turn_id;
        let mut preview = capture(&db, &invocation);
        for (index, id) in [(0, "duplicate"), (1, "duplicate"), (2, "known")] {
            preview
                .apply(mf_chat::PreviewEvent {
                    invocation: invocation.clone(),
                    delta: mf_chat::ToolCallDelta {
                        model_call_id: "model".into(),
                        index,
                        arguments: index.to_string(),
                        id: Some(id.into()),
                        name: Some("search".into()),
                    }
                    .into(),
                })
                .unwrap();
        }
        let executions = ["duplicate", "known"]
            .into_iter()
            .map(|id| {
                (
                    id.into(),
                    mf_chat::ToolExecution {
                        name: "search".into(),
                        phase: Some(mf_chat::ToolExecutionPhase::Running),
                        duration_ns: None,
                    },
                )
            })
            .collect();
        let subagent_cache = history::SubAgentCache::default();
        let LiveMessages {
            messages,
            unmatched,
        } = live_messages(
            turn,
            &preview.segments,
            &executions,
            &preview.subagents,
            &preview.subagent_order,
            &[],
            &subagent_cache,
        );
        let [message] = messages.as_slice() else {
            panic!("expected one preview batch");
        };
        let [first, second, known] = message.tools.as_slice() else {
            panic!("expected two anonymous previews and one known group");
        };
        let [observed] = unmatched.as_slice() else {
            panic!("expected one observation without a known model-call identity");
        };
        assert_ne!(first.key, second.key);
        assert!(first.execution.is_none() && second.execution.is_none());
        assert!(first.title.ends_with("[index 0]") && second.title.ends_with("[index 1]"));
        assert_eq!(known.key, tool_key(turn, "known"));
        assert!(known.execution.is_some() && known.arguments.is_some());
        assert_eq!(observed.key, tool_key(turn, "duplicate"));
        assert!(observed.execution.is_some() && observed.arguments.is_none());
    }

    #[test]
    fn tool_observations_label_live_calls_even_with_the_flow_panel_hidden() {
        use mf_runtime::ValueRef;
        use mf_telemetry::{
            event::{Event, LifecycleEvent, LoopPassOutcome, LoopPathEntry},
            identity::{RunId, WorkflowId},
            observation::LocalRecord,
        };

        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let run = LocalRun::start(
            Command::new("true"),
            launch.runner.description().clone(),
            RunId::new(),
            1024,
        )
        .unwrap();
        let observation = run.observation();
        let metrics = observation.reader.tool_metrics().clone();
        view.observation = Some(observation);
        view.show_execution = false;
        view.running = true;
        let (_dir, db, invocation) = preview_turn();
        let mut preview = capture(&db, &invocation);
        preview
            .apply(mf_chat::PreviewEvent {
                invocation,
                delta: mf_chat::ToolCallDelta {
                    model_call_id: "model".into(),
                    index: 0,
                    arguments: "{\"query\":\"test\"}".into(),
                    id: Some("matched".into()),
                    name: Some("search".into()),
                }
                .into(),
            })
            .unwrap();
        view.preview = preview.frame;
        let screen = render(&view, 100, 25);
        assert!(screen.contains("Tool call search [matched]") && !screen.contains("[Running]"));

        let run_id = RunId::new();
        let observe = |id: &str, terminal: Option<LoopPassOutcome>| {
            let scope = vec![LoopPathEntry::Call { call_id: id.into() }];
            metrics.observe_snapshot(
                run_id,
                &scope,
                &ValueRef::from(serde_json::json!({
                    "call": {"id": id, "name": "search", "arguments": {}}
                })),
            );
            let mut path = scope;
            path.push(LoopPathEntry::Call {
                call_id: "selected".into(),
            });
            let observe = |sequence: i64, event| {
                metrics.observe(
                    LocalRecord::Finite(&LifecycleEvent {
                        workflow_id: WorkflowId::from_definition(&"test", &[]).unwrap(),
                        run_id,
                        sequence: sequence.try_into().unwrap(),
                        event,
                    }),
                    false,
                )
            };
            observe(
                1,
                Event::CallStarted {
                    path: path.clone(),
                    elapsed_ns: 10.try_into().unwrap(),
                },
            );
            if let Some(outcome) = terminal {
                observe(
                    2,
                    Event::CallFinished {
                        path,
                        elapsed_ns: 11.try_into().unwrap(),
                        outcome,
                    },
                );
            }
        };
        observe("matched", None);
        observe("failed", Some(LoopPassOutcome::Failed));
        observe("done", Some(LoopPassOutcome::Completed));
        observe("stopped", None);
        observe("ambiguous", Some(LoopPassOutcome::Failed));
        observe("ambiguous", Some(LoopPassOutcome::Completed));
        let screen = render(&view, 100, 25);
        for expected in [
            "[+] [Running] Tool call search [matched]",
            "[+] [Failed] Tool call search [failed]",
            "[+] [Succeeded] Tool call search [done]",
            "[+] [Running] Tool call search [stopped]",
            "[+] [Unknown] Tool call search [ambiguous]",
        ] {
            assert!(screen.contains(expected), "{screen}");
        }
        assert!(!screen.contains("Tool result") && !screen.contains("Flow execution"));
        assert!(!screen.contains("Tool execution"));
        assert_eq!(screen.matches("[matched]").count(), 1);
        assert_eq!(screen.matches("Assistant").count(), 1);
        assert_eq!(
            row_of(&screen, "Observed tools"),
            row_of(&screen, "[matched]") + 2
        );
        assert_eq!(
            row_of(&screen, "[done]"),
            row_of(&screen, "[ambiguous]") + 2
        );
        metrics.close(true);
        let screen = render(&view, 100, 25);
        assert!(screen.contains("[+] [Interrupted] Tool call search [matched]"));
        assert!(screen.contains("[+] [Interrupted] Tool call search [stopped]"));
        assert!(screen.contains("[+] [Succeeded] Tool call search [done]"));
        view.toggle_tool();
        let opened = render(&view, 100, 25);
        assert!(opened.contains("[-] [Interrupted] Tool call search [stopped]"));
        assert!(opened.contains("No argument preview"));
        view.running = false;
        let stopped = render(&view, 100, 25);
        assert!(!stopped.contains("[failed]") && !stopped.contains("[Running]"));
    }

    #[test]
    fn execution_panel_toggle_preserves_observation_drafts_and_preferences() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();
        assert!(view.show_execution);
        view.editor.insert("first prompt");
        view.submit(&controller);
        pump(&mut view, &controller, |view| view.observation.is_some());
        let invocation = view.active.as_ref().unwrap().invocation.call_id.clone();
        view.editor.insert("next draft");
        view.mode = Mode::Browse;
        let toggle = KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL);
        view.key(toggle, &controller);
        assert!(!view.show_execution);
        assert!(view.mode == Mode::Browse);
        for (width, height) in [(180, 40), (80, 32), (60, 18)] {
            let text = render(&view, width, height);
            assert!(
                !text.contains("Flow execution") && !text.contains("Flow:"),
                "{text}"
            );
            assert!(text.contains("next draft"), "{text}");
        }
        view.key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            &controller,
        );
        view.selected = view
            .actions()
            .iter()
            .position(|(action, label)| {
                *action == Action::ToggleExecution && label.starts_with("Show")
            })
            .unwrap();
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        assert!(view.show_execution);
        assert!(render(&view, 180, 40).contains("Flow: Running"));
        assert!(controller.busy());
        assert_eq!(view.active.as_ref().unwrap().invocation.call_id, invocation);
        assert_eq!(view.editor.text, "next draft");
        assert!(view.actions().iter().any(|(action, label)| {
            *action == Action::ToggleExecution && label.starts_with("Hide")
        }));
        view.key(toggle, &controller);
        controller.cancel();
        pump(&mut view, &controller, |view| {
            view.active.is_none() && !view.history.pages().is_empty()
        });
        assert!(view.observation.is_some());
        assert!(!render(&view, 180, 40).contains("Flow execution"));
        view.act(Action::New, &controller);
        assert!(!view.show_execution);
        view.editor.insert("another turn");
        view.submit(&controller);
        pump(&mut view, &controller, |view| view.observation.is_some());
        assert!(!view.show_execution);
        view.key(toggle, &controller);
        assert!(render(&view, 180, 40).contains("Flow: Running"));
        controller.close().unwrap();
    }

    #[test]
    fn multiline_submission_preserves_new_edits_and_blocks_switching_until_cancelled() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();
        view.submit(&controller);
        assert!(!controller.busy());
        view.editor.insert("hello 🦀");
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.editor.text, "hello 🦀\n");
        assert!(!controller.busy());
        view.editor.insert("second line");
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            &controller,
        );
        view.editor.insert(" + new draft");
        pump(&mut view, &controller, |view| view.active.is_some());
        assert!(view.editor.text.ends_with(" + new draft"));
        let edited = view.editor.text.clone();
        view.submit(&controller);
        assert_eq!(view.pending_inputs(&controller).next[0].as_ref(), edited);
        assert!(view.editor.text.is_empty());
        let session = view.session.as_ref().unwrap().id.clone();
        view.key(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
            &controller,
        );
        assert_eq!(view.session.as_ref().unwrap().id, session);
        assert!(view.notice.contains("before switching"));
        view.key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            &controller,
        );
        view.selected = view
            .actions()
            .iter()
            .position(|(action, _)| *action == Action::Quit)
            .unwrap();
        view.key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &controller,
        );
        pump(&mut view, &controller, |view| {
            view.active.is_none() && !view.history.pages().is_empty()
        });
        assert!(matches!(view.actions()[view.selected].0, Action::Quit));
        view.key(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
            &controller,
        );
        assert!(view.session.is_none());
        view.key(
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
            &controller,
        );
        pump(&mut view, &controller, |view| view.sessions.is_some());
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        pump(&mut view, &controller, |view| {
            !view.history.pages().is_empty()
        });
        assert_eq!(view.session.as_ref().unwrap().id, session);
        assert_eq!(view.editor.text, edited);
        assert!(controller.withdraw_last_next(&session).is_none());
        controller.close().unwrap();
    }

    #[test]
    fn conversation_and_commands_remain_readable_without_management_panels() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let run = LocalRun::start(
            Command::new(launch.runner.executable()),
            launch.runner.description().clone(),
            mf_telemetry::identity::RunId::new(),
            1024,
        )
        .unwrap();
        let observation = run.observation();
        drop(run);
        assert_eq!(
            observation.reader.snapshot().lifecycle.completeness,
            crate::state::Completeness::UnverifiedTail
        );
        view.observation = Some(observation);
        let database = ChatDatabase::open(&launch.options.database_path).unwrap();
        let session = database
            .create_session("default", None, Some("Review a workflow".into()))
            .unwrap();
        let started = database
            .begin_turn(
                &session.id,
                "How should we simplify this workflow?",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: None,
                },
                None,
            )
            .unwrap();
        database
            .complete_turn(
                started.invocation,
                mf_chat::ConversationResult::assistant(
                    "Keep one execution lane and move infrequent actions into the command palette.",
                ),
            )
            .unwrap();
        view.history
            .insert(database.display_page(&session.id, 50, None).unwrap());
        view.session = Some(session);
        view.notice.clear();
        view.editor
            .insert("Show me the next step.\nKeep the changes focused.");
        let chat = render(&view, 100, 30);
        assert!(chat.contains("Alt+Enter send"));
        assert!(chat.contains("How should we simplify"));
        assert!(!chat.contains("Automatic titles"));
        assert!(!chat.contains("Transcript / outcomes / usage"));
        assert!(!chat.contains(&view.session.as_ref().unwrap().id));
        view.mode = Mode::Commands;
        let commands = render(&view, 100, 30);
        assert!(commands.contains("New chat") && commands.contains("Switch chat"));
        assert!(!commands.contains("Archive") && !commands.contains("Usage"));
        let compact = render(&view, 60, 18);
        assert!(compact.contains("Switch chat"));
        if let Some(directory) = std::env::var_os("MF_CHAT_PREVIEW_DIR") {
            let directory = PathBuf::from(directory);
            std::fs::create_dir_all(&directory).unwrap();
            for (name, text) in [
                ("chat.txt", chat),
                ("commands.txt", commands),
                ("compact.txt", compact),
            ] {
                std::fs::write(directory.join(name), text).unwrap();
            }
        }
    }

    #[test]
    fn unicode_editing_and_clearing_keep_admission_revisions_distinct() {
        let mut editor = Editor::default();
        editor.insert("A🦀e\u{301}\nB");
        editor.key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(editor.cursor, "A🦀e\u{301}\n".len());
        editor.key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        editor.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(editor.text, "A🦀e\nB");
        editor.cursor = 1;
        editor.key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(editor.cursor, "A🦀".len());
        editor.key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        editor.key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        editor.key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
        assert_eq!(editor.text, "A🦀\nB");
        let before = editor.text.clone();
        editor.insert(&"x".repeat(MAX_EDITOR_BYTES));
        assert_eq!(editor.text, before);
        editor.insert("\x1b[31m");
        assert!(!safe(&editor.text).contains('\x1b'));
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();
        view.editor.insert("submitted");
        let submitted = view.editor.revision;
        view.key(
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            &controller,
        );
        view.editor.insert("replacement");
        assert_ne!(view.editor.revision, submitted);
        controller.close().unwrap();
    }

    fn choose(view: &mut ChatView, controller: &ChatController, action: Action) -> bool {
        view.key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            controller,
        );
        view.selected = view
            .actions()
            .iter()
            .position(|(candidate, _)| *candidate == action)
            .unwrap();
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            controller,
        )
    }

    #[test]
    fn session_and_history_navigation_preserve_drafts_and_exclude_stale_retries() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();
        view.act(Action::Switch, &controller);
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        pump(&mut view, &controller, |v| v.sessions.is_some());
        assert!(
            view.session_rows()
                .iter()
                .any(|row| row == "No saved chats yet")
        );
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        let database = controller.test_db();
        let first = database
            .create_session("default", None, Some("History".into()))
            .unwrap();
        for index in 0..55 {
            database
                .create_session("default", None, Some(format!("chat-{index}")))
                .unwrap();
        }
        for index in 0..28 {
            let started = database
                .begin_turn(
                    &first.id,
                    &format!("prompt-{index}"),
                    mf_chat::ModelIdentity {
                        profile: "default".into(),
                        model: None,
                    },
                    None,
                )
                .unwrap();
            if index == 0 {
                database
                    .fail_turn(started.invocation, "failed", "old failure")
                    .unwrap();
            } else {
                database
                    .complete_turn(
                        started.invocation,
                        mf_chat::ConversationResult::assistant(format!("reply-{index}")),
                    )
                    .unwrap();
            }
        }
        view.editor.insert("new chat draft");
        choose(&mut view, &controller, Action::Switch);
        pump(&mut view, &controller, |v| v.sessions.is_some());
        assert!(view.session_rows().iter().any(|row| row == "More chats..."));
        view.selected = view.sessions.as_ref().unwrap().sessions.len();
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        pump(&mut view, &controller, |v| v.sessions.is_some());
        assert!(view.session_rows().iter().any(|row| row == "First page"));
        view.selected = view.session_rows().len() - 1;
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        pump(&mut view, &controller, |v| v.sessions.is_some());
        view.selected = view
            .sessions
            .as_ref()
            .unwrap()
            .sessions
            .iter()
            .position(|s| s.id == first.id)
            .unwrap();
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        pump(&mut view, &controller, |v| !v.history.pages().is_empty());
        assert!(render(&view, 80, 24).contains("reply-27"));
        assert!(view.retry_turn().is_none());
        let before = page_up_to_gap(&mut view, &controller);
        read_visible_history(&mut view, &controller);
        let after = render(&view, 80, 24);
        assert_saved_rows_stay(&before, &after, "reply-");
        assert_eq!(view.history.pages()[0].messages[0].sequence, 0);
        assert!(view.scroll.get() > 0 && view.retry_turn().is_none());
        choose(&mut view, &controller, Action::Latest);
        assert!(render(&view, 80, 24).contains("reply-27"));
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        for key in [
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::PageUp,
            KeyCode::PageDown,
        ] {
            view.key(KeyEvent::new(key, KeyModifiers::NONE), &controller);
        }
        assert_eq!(view.scroll.get(), 0);
        assert!(render(&view, 80, 24).contains("Enter send"));
        view.key(
            KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE),
            &controller,
        );
        for key in [KeyCode::PageUp, KeyCode::PageDown] {
            view.key(KeyEvent::new(key, KeyModifiers::NONE), &controller);
        }
        choose(&mut view, &controller, Action::New);
        assert_eq!(view.editor.text, "new chat draft");
        view.key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.selected, 0);
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        assert!(choose(&mut view, &controller, Action::Quit));
        controller.close().unwrap();
    }

    #[test]
    fn failed_launch_restores_the_prompt_and_query_errors_do_not_clear_pending_admission() {
        let root = tempfile::tempdir().unwrap();
        let mut launch = super::super::tests::launch(root.path());
        std::fs::remove_file(launch.runner.executable()).unwrap();
        launch.options.run.verbose = 1;
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();
        controller
            .send(ChatCommand::Load {
                session_id: "missing".into(),
                before: None,
            })
            .unwrap();
        view.editor.insert("keep this prompt");
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        let event = super::super::tests::next(&controller);
        assert!(matches!(
            &event,
            ChatEvent::Error {
                admission: false,
                ..
            }
        ));
        view.event(event, &controller);
        assert!(view.pending.is_some());
        pump(&mut view, &controller, |v| {
            v.notice.contains("could not launch") && !v.history.pages().is_empty()
        });
        assert!(view.outcome.contains("could not launch"));
        assert_eq!(view.editor.text, "keep this prompt");
        assert!(view.retry_turn().is_some());
        assert!(!controller.busy());
        controller
            .send(ChatCommand::Submit {
                session_id: None,
                prompt: "  ".into(),
            })
            .unwrap();
        pump(&mut view, &controller, |v| {
            v.notice.contains("prompt must not be empty")
        });
        assert_eq!(
            controller
                .test_db()
                .list_sessions(false, 50, None)
                .unwrap()
                .sessions
                .len(),
            1
        );
        assert_eq!(view.editor.text, "keep this prompt");
        controller.close().unwrap();
    }

    #[test]
    fn failed_followup_admission_restores_the_entire_queue_and_newer_edits() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let gate = root.path().join("release");
        std::fs::write(
            launch.runner.executable().with_extension("script"),
            format!(
                "{}\nwhile not Path({gate:?}).exists(): time.sleep(0.02)\nemit({{'append':{{'status':'succeeded','messages':[{{'role':'assistant','content':'done'}}],'usages':[]}}}})\nfinish()\n",
                super::super::tests::HOSTED_RUNNER
            ),
        )
        .unwrap();
        let controller = ChatController::open(launch).unwrap();
        view.editor.insert("original");
        view.submit(&controller);
        pump(&mut view, &controller, |v| v.running);
        for text in ["first", "second"] {
            view.editor.insert(text);
            view.submit(&controller);
        }
        view.editor.insert("draft");
        let id = &view.session.as_ref().unwrap().id;
        controller.test_db().archive_session(id).unwrap();
        std::fs::write(gate, "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while controller.busy() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        // The worker already stopped, but delayed presentation must keep this session selected
        // across its predecessor's Finished event until the admission error restores the draft.
        loop {
            let event = super::super::tests::next(&controller);
            let handoff = matches!(event, ChatEvent::Finished { .. });
            let failed = matches!(
                event,
                ChatEvent::Error {
                    admission: true,
                    ..
                }
            );
            view.event(event, &controller);
            if handoff {
                assert!(matches!(view.pending, Some(Admission::Queued(_))));
                view.act(Action::New, &controller);
                assert!(view.session.is_some());
                view.submit(&controller);
                assert_eq!(view.editor.text, "draft");
                assert_eq!(view.notice, ChatRunError::NextTurnClosed.to_string());
            }
            if failed {
                break;
            }
        }
        assert_eq!(view.editor.text, "first\n\nsecond\n\ndraft");
        assert!(view.pending.is_none());
        controller.close().unwrap();
    }

    #[test]
    fn cancelling_a_followup_queue_restores_even_a_full_editor_without_resubmitting() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();
        view.editor.insert("initial");
        view.submit(&controller);
        pump(&mut view, &controller, |v| v.running);
        view.withdraw_last(&controller, InputQueue::NextTurn);
        assert_eq!(view.notice, "No pending next-turn input to withdraw");
        view.editor.insert("queued");
        view.submit(&controller);
        let draft = "x".repeat(MAX_EDITOR_BYTES);
        view.editor.insert(&draft);
        view.editor.cursor = 1;
        view.key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &controller,
        );
        view.submit(&controller);
        assert_eq!(view.notice, ChatRunError::Cancelled.to_string());
        pump(&mut view, &controller, |v| !v.running);
        assert_eq!(view.editor.text, format!("queued\n\n{draft}"));
        assert_eq!(view.editor.cursor, 9);
        controller.close().unwrap();
    }

    #[test]
    fn raw_result_recovery_keeps_discard_available_after_storage_queries_fail() {
        let root = tempfile::tempdir().unwrap();
        let mut launch = super::super::tests::launch(root.path());
        let state = root.path().join("state");
        let offline = root.path().join("offline");
        launch.options.database_path = state.join("chat.sqlite");
        let path = launch.options.database_path.clone();
        std::fs::write(
            launch.runner.executable().with_extension("script"),
            format!(
                "{}\nimport signal\ntime.sleep(0.3)\nemit({{'append':{{'status':'succeeded','messages':[{{'role':'assistant','content':'paid reply'}}],'usages':[]}}}})\nfinish()\nprint('runner diagnostic', file=sys.stderr, flush=True)\nos.kill(os.getpid(), signal.SIGTERM)\n",
                super::super::tests::HOSTED_RUNNER
            ),
        )
        .unwrap();
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();
        view.editor.insert("question");
        view.submit(&controller);
        pump(&mut view, &controller, |v| v.observation.is_some());
        view.editor.insert("wait for a commit");
        view.submit(&controller);
        view.editor.insert("new draft");
        std::fs::rename(&state, &offline).unwrap();
        std::fs::write(&state, "unavailable").unwrap();
        pump(&mut view, &controller, |v| v.retained);
        assert_eq!(view.editor.text, "wait for a commit\n\nnew draft");
        view.submit(&controller);
        assert_eq!(view.notice, ChatRunError::Busy.to_string());
        assert!(controller.busy());
        assert!(view.outcome.contains("runner diagnostic"));
        assert!(render(&view, 80, 24).contains("recover reply"));
        choose(&mut view, &controller, Action::New);
        assert!(view.session.is_some());
        std::fs::remove_file(&state).unwrap();
        std::fs::rename(&offline, &state).unwrap();
        choose(&mut view, &controller, Action::Discard);
        pump(&mut view, &controller, |v| {
            !v.retained && v.notice.contains("cancelled")
        });
        let session = view.session.as_ref().unwrap().id.clone();
        controller.close().unwrap();
        let database = ChatDatabase::open(path).unwrap();
        let messages = database.messages(&session, 50, None).unwrap().messages;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].turn_state, "cancelled");
    }
    #[test]
    fn canonical_results_replace_previews_and_stale_turn_events_are_ignored() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let session = controller
            .test_db()
            .create_session("default", None, None)
            .unwrap();
        let invocation = admitted(controller.test_db(), &session.id, "hello");
        view.pending = Some(Admission::Retry);
        assert!(render(&view, 100, 30).contains(LOADING_FRAMES));
        view.event(
            ChatEvent::Submitted {
                session: session.clone(),
                invocation: invocation.clone(),
                prompt: "hello".into(),
            },
            &controller,
        );
        assert!(render(&view, 100, 30).contains(LOADING_FRAMES));
        let mut preview = capture(controller.test_db(), &invocation);
        preview
            .apply(mf_chat::PreviewEvent {
                invocation: invocation.clone(),
                delta: mf_chat::TextDelta {
                    text: "**draft prefix**".into(),
                    model_call_id: "model-call".into(),
                }
                .into(),
            })
            .unwrap();
        preview
            .apply(mf_chat::PreviewEvent {
                invocation: invocation.clone(),
                delta: mf_chat::TextDelta {
                    text: "second call output".into(),
                    model_call_id: "second-call".into(),
                }
                .into(),
            })
            .unwrap();
        view.event(
            ChatEvent::Preview {
                invocation: invocation.clone(),
                preview: preview.frame.clone(),
            },
            &controller,
        );
        let screen = render(&view, 100, 30);
        assert!(screen.contains("draft prefix"));
        assert!(screen.contains("second call output"));
        assert_eq!(screen.matches("Assistant").count(), 2);
        assert!(screen.contains(LOADING_FRAMES));
        assert!(!screen.contains("provisional"));
        assert!(!screen.contains("segment"));
        let finish = |invocation: Invocation, text: &str| ChatEvent::Finished {
            invocation: invocation.clone(),
            resolution: Ok(ReconciledCompletion {
                state: CompletionState::Committed(mf_chat::Completion {
                    invocation,
                    result: mf_chat::ConversationResult::assistant(text),
                }),
                diagnostics: vec![],
            }),
            status: None,
            stderr: String::new(),
            capture_error: None,
        };
        view.event(
            finish(invocation.clone(), "**canonical reply**"),
            &controller,
        );
        let screen = render(&view, 100, 30);
        assert!(screen.contains("canonical reply"));
        assert!(!screen.contains("**"));
        assert_eq!(
            view.reply
                .as_ref()
                .unwrap()
                .messages
                .last()
                .unwrap()
                .content()
                .load()
                .unwrap(),
            "**canonical reply**"
        );
        assert!(!screen.contains("draft prefix"));
        assert!(!screen.contains(LOADING_FRAMES));
        let next = Invocation::new(&session.id);
        view.event(
            ChatEvent::Submitted {
                session,
                invocation: next.clone(),
                prompt: "next".into(),
            },
            &controller,
        );
        view.event(
            ChatEvent::Preview {
                invocation: invocation.clone(),
                preview: preview.frame,
            },
            &controller,
        );
        view.event(finish(invocation, "stale final"), &controller);
        assert_eq!(view.active.as_ref().unwrap().invocation, next);
        assert!(!render(&view, 100, 30).contains("stale final"));
        controller.close().unwrap();
    }

    #[test]
    fn previews_keep_their_rows_and_spinner_placement_across_completion() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let session = controller
            .test_db()
            .create_session("default", None, None)
            .unwrap();
        let begun = controller
            .test_db()
            .begin_turn(
                &session.id,
                "question",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: None,
                },
                None,
            )
            .unwrap();
        let invocation = begun.invocation.clone();
        view.event(
            ChatEvent::Submitted {
                session: session.clone(),
                invocation: invocation.clone(),
                prompt: "question".into(),
            },
            &controller,
        );
        let mut preview = capture(controller.test_db(), &invocation);
        preview
            .apply(mf_chat::PreviewEvent {
                invocation: invocation.clone(),
                delta: mf_chat::TextDelta {
                    text: "streamed answer".into(),
                    model_call_id: "model-call".into(),
                }
                .into(),
            })
            .unwrap();
        view.event(
            ChatEvent::Preview {
                invocation: invocation.clone(),
                preview: preview.frame,
            },
            &controller,
        );
        let streamed = render(&view, 80, 30);
        let label = streamed
            .lines()
            .find(|line| line.contains("Assistant"))
            .unwrap()
            .trim_end();
        assert!(label.starts_with("Assistant "), "{label}");
        assert!(
            LOADING_FRAMES.contains(&label.chars().nth(10).unwrap()),
            "{label}"
        );
        assert_eq!(row_of(&streamed, "question"), 2);
        assert_eq!(row_of(&streamed, "streamed answer"), 5);
        assert!(!streamed.contains("FTT"));
        let completion = controller
            .test_db()
            .complete_turn(
                invocation.clone(),
                mf_chat::ConversationResult::assistant("streamed answer"),
            )
            .unwrap();
        view.event(
            ChatEvent::Finished {
                invocation: invocation.clone(),
                resolution: Ok(ReconciledCompletion {
                    state: CompletionState::Committed(completion),
                    diagnostics: vec![],
                }),
                status: None,
                stderr: String::new(),
                capture_error: None,
            },
            &controller,
        );
        let finished = render(&view, 80, 30);
        assert_eq!(row_of(&finished, "question"), 2);
        assert_eq!(row_of(&finished, "streamed answer"), 5);
        assert!(!finished.contains(LOADING_FRAMES));
        assert!(finished.contains("FTT"));
        let page = controller
            .test_db()
            .display_page(&session.id, 50, None)
            .unwrap();
        view.event(
            ChatEvent::Loaded {
                session,
                page,
                context_tokens: None,
            },
            &controller,
        );
        assert!(view.active.is_none());
        let loaded = render(&view, 80, 30);
        assert_eq!(row_of(&loaded, "question"), 2);
        assert_eq!(row_of(&loaded, "streamed answer"), 5);
        assert_eq!(loaded.matches("FTT").count(), 1);
        controller.close().unwrap();
    }

    #[test]
    fn repeated_terminal_diagnostics_preserve_distinct_root_causes() {
        let mut output = String::new();
        let wrapper = "Workflow ended without a terminal conversation result";
        let root = "DeepSeek fetch request failed with HTTP 404 Not Found";
        append_diagnostic(&mut output, wrapper);
        append_diagnostic(&mut output, wrapper);
        append_diagnostic(&mut output, &format!("\n{wrapper}\n{root}\n"));
        append_diagnostic(&mut output, "   ");
        assert_eq!(output, format!("{wrapper}\n{root}"));
    }

    #[test]
    fn failed_prefixes_are_marked_incomplete_and_full_recovery_replies_replace_them() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let session = controller
            .test_db()
            .create_session("default", None, None)
            .unwrap();
        let invocation = admitted(controller.test_db(), &session.id, "hello");
        view.event(
            ChatEvent::Submitted {
                session,
                invocation: invocation.clone(),
                prompt: "hello".into(),
            },
            &controller,
        );
        let mut preview = capture(controller.test_db(), &invocation);
        preview
            .apply(mf_chat::PreviewEvent {
                invocation: invocation.clone(),
                delta: mf_chat::TextDelta {
                    model_call_id: "model-call".into(),
                    text: "partial text".into(),
                }
                .into(),
            })
            .unwrap();
        controller
            .test_db()
            .fail_turn(invocation.clone(), "cancelled", "stopped")
            .unwrap();
        preview.stage(&[mf_chat::TextDelta {
            model_call_id: "model-call".into(),
            text: "undurable".into(),
        }
        .into()]);
        view.preview = preview.frame;
        view.event(
            ChatEvent::Finished {
                invocation: invocation.clone(),
                resolution: Ok(ReconciledCompletion {
                    state: CompletionState::NotBegun,
                    diagnostics: vec![],
                }),
                status: None,
                stderr: (0..40).map(|i| format!("Diagnostic {i}\n")).collect(),
                capture_error: None,
            },
            &controller,
        );
        let screen = render(&view, 100, 30);
        assert!(screen.contains("partial text"));
        assert!(screen.contains("Response unfinished"));
        assert!(screen.contains("[Live preview unavailable: model call"));
        assert!(!screen.contains("undurable"));
        assert!(!screen.contains(LOADING_FRAMES));
        view.event(
            ChatEvent::Finished {
                invocation: invocation.clone(),
                resolution: Ok(ReconciledCompletion {
                    state: CompletionState::Uncommitted(UncommittedCompletion {
                        database_path: controller.test_db().path().to_owned(),
                        completion: mf_chat::Completion {
                            invocation,
                            result: mf_chat::ConversationResult::assistant(
                                "complete unsaved reply",
                            ),
                        },
                    }),
                    diagnostics: vec![],
                }),
                status: None,
                stderr: String::new(),
                capture_error: None,
            },
            &controller,
        );
        let screen = render(&view, 100, 30);
        assert!(screen.contains("complete unsaved reply"));
        assert!(screen.contains("not saved"));
        assert!(!screen.contains("[Live preview unavailable:"));
        assert!(!screen.contains("partial text"));
        assert!(view.retained);
        controller.close().unwrap();
    }

    #[test]
    fn failed_calls_keep_unrepresented_previews_beside_audit_messages() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let (_dir, db, invocation) = preview_turn();
        let mut preview = capture(&db, &invocation);
        for (call_id, text) in [
            ("first", "first provisional"),
            ("recorded", "recorded partial"),
            ("missing", "unrecorded partial"),
        ] {
            preview
                .apply(mf_chat::PreviewEvent {
                    invocation: invocation.clone(),
                    delta: mf_chat::TextDelta {
                        model_call_id: call_id.into(),
                        text: text.into(),
                    }
                    .into(),
                })
                .unwrap();
        }
        for (index, id) in ["recorded-tool", "pending-tool"].into_iter().enumerate() {
            preview
                .apply(mf_chat::PreviewEvent {
                    invocation: invocation.clone(),
                    delta: mf_chat::ToolCallDelta {
                        model_call_id: "missing".into(),
                        index: index as u64,
                        arguments: "{}".into(),
                        id: Some(id.into()),
                        name: Some("lookup".into()),
                    }
                    .into(),
                })
                .unwrap();
        }
        let mut reply = mf_chat::ConversationResult::append(
            serde_json::from_value(serde_json::json!([
                {"role":"assistant", "content":"recorded partial", "tool_calls":[
                    {"id":"recorded-tool", "name":"lookup", "arguments":{}}
                ]}
            ]))
            .unwrap(),
        );
        reply.status = "failed".into();
        reply.error = Some("Provider failed".into());
        reply.usages = serde_json::from_value(serde_json::json!([
            {"call_id":"first", "model":"fixture"},
            {"call_id":"recorded", "model":"fixture", "error":"provider failed"},
            {"call_id":"missing", "model":"fixture", "error":"provider failed"}
        ]))
        .unwrap();
        reply.validate().unwrap();
        view.preview = preview.frame;
        view.preview.incomplete = true;
        view.present_result(reply, true, None);
        let [partial, pending] = view.preview.segments.as_slice() else {
            panic!("expected only the failed previews absent from the audit transcript");
        };
        assert_eq!(partial.model_call_id, "missing");
        assert_eq!(partial.text.load().unwrap(), "unrecorded partial");
        assert_eq!(
            pending.tool.as_ref().unwrap().id.as_deref(),
            Some("pending-tool")
        );
        assert!(view.shows_previews());
    }

    #[test]
    fn appended_summary_usage_does_not_announce_a_saved_checkpoint() {
        let mut result = mf_chat::ConversationResult::assistant("Answer");
        result.usages = serde_json::from_value(serde_json::json!([{
            "call_id": "summary", "model": "fixture", "attribution": {"purpose":"compaction"}
        }]))
        .unwrap();
        assert_eq!(
            committed_notice(&result),
            "Saved; compaction attempted; no checkpoint saved"
        );
        assert_eq!(
            PresentedResult::status(&result, true).as_deref(),
            Some("[compaction attempted; no checkpoint saved]")
        );
        assert_eq!(
            PresentedResult::status(&result, false).as_deref(),
            Some("[not saved] Model context update pending")
        );
    }

    #[test]
    fn live_compacting_status_renders_for_host_and_clears_after_settlement() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let session = controller
            .test_db()
            .create_session("default", None, None)
            .unwrap();
        let begun = controller
            .test_db()
            .begin_turn(
                &session.id,
                "Long conversation turn",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: None,
                },
                None,
            )
            .unwrap();
        let invocation = begun.invocation.clone();
        view.event(
            ChatEvent::Submitted {
                session: session.clone(),
                invocation: invocation.clone(),
                prompt: "Long conversation turn".into(),
            },
            &controller,
        );
        let mut preview = capture(controller.test_db(), &invocation);
        preview
            .apply(mf_chat::PreviewEvent {
                invocation: invocation.clone(),
                delta: mf_chat::TextDelta {
                    model_call_id: "model-1".into(),
                    text: "Assistant answer".into(),
                }
                .into(),
            })
            .unwrap();
        view.preview = preview.frame;

        // Stale invocation compaction events must be ignored.
        view.event(
            ChatEvent::Compacting {
                invocation: Invocation::new(&session.id),
                active: true,
            },
            &controller,
        );
        assert!(!view.is_compacting());

        // Active host compaction renders in both transcript status and footer notice.
        view.event(
            ChatEvent::Compacting {
                invocation: invocation.clone(),
                active: true,
            },
            &controller,
        );
        assert!(view.is_compacting());
        let compacting_screen = render(&view, 100, 30);
        assert!(
            compacting_screen.contains("Assistant answer"),
            "{compacting_screen}"
        );
        assert_eq!(
            compacting_screen.matches("Compacting context...").count(),
            2,
            "expected compacting indicator in both transcript and footer:\n{compacting_screen}"
        );

        // Settled compacted completion shows token count and clears live compacting state.
        let compacted_result = mf_chat::ConversationResult {
            status: "succeeded".into(),
            update: mf_chat::MessageUpdate::ReplaceContext {
                context_messages: vec![mf_chat::ChatMessage::User {
                    content: "Summary body".into(),
                    metadata: Some(
                        serde_json::from_value(serde_json::json!({
                            "compaction": {"tokens_before": 12400}
                        }))
                        .unwrap(),
                    ),
                }],
                display_messages: vec![mf_chat::ChatMessage::Assistant {
                    content: "Assistant answer".into(),
                    tool_calls: None,
                    metadata: None,
                }],
            },
            usages: serde_json::from_value(serde_json::json!([
                {"call_id": "main-1", "model": "fixture"},
                {"call_id": "compact-1", "model": "fixture", "attribution": {"purpose": "compaction"}}
            ]))
            .unwrap(),
            error: None,
            title: None,
        };
        compacted_result.validate().unwrap();
        let completion = controller
            .test_db()
            .complete_turn(invocation.clone(), compacted_result)
            .unwrap();
        view.event(
            finish(invocation, CompletionState::Committed(completion)),
            &controller,
        );
        assert!(!view.is_compacting());
        let settled = render(&view, 100, 30);
        assert!(!settled.contains("Compacting context..."), "{settled}");
        assert!(
            settled.contains("[context compacted from 12.4k tokens]"),
            "{settled}"
        );
        assert!(
            settled.contains("Saved; context compacted from 12.4k tokens"),
            "{settled}"
        );

        // Persisted history reload preserves a compaction marker on the compacted turn.
        let page = controller
            .test_db()
            .display_page(&session.id, 50, None)
            .unwrap();
        view.event(
            ChatEvent::Loaded {
                session,
                page,
                context_tokens: None,
            },
            &controller,
        );
        let loaded = render(&view, 100, 30);
        assert!(
            loaded.contains("[context compacted from 12.4k tokens]"),
            "{loaded}"
        );
        controller.close().unwrap();
    }

    #[test]
    fn failed_and_custom_compaction_statuses_render_distinctly() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let session = controller
            .test_db()
            .create_session("default", None, None)
            .unwrap();

        // Turn 1: failed compaction preserves primary answer and marks compaction failure.
        let begun_failed = controller
            .test_db()
            .begin_turn(
                &session.id,
                "First question",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: None,
                },
                None,
            )
            .unwrap();
        let mut failed_compact = mf_chat::ConversationResult::assistant("First answer");
        failed_compact.usages = serde_json::from_value(serde_json::json!([
            {"call_id": "main-1", "model": "fixture"},
            {"call_id": "compact-1", "model": "fixture", "attribution": {"purpose": "compaction"}, "error": "HTTP 500"}
        ]))
        .unwrap();
        let completion = controller
            .test_db()
            .complete_turn(begun_failed.invocation.clone(), failed_compact)
            .unwrap();
        view.event(
            ChatEvent::Submitted {
                session: session.clone(),
                invocation: begun_failed.invocation.clone(),
                prompt: "First question".into(),
            },
            &controller,
        );
        view.event(
            finish(
                begun_failed.invocation,
                CompletionState::Committed(completion),
            ),
            &controller,
        );
        let screen = render(&view, 100, 30);
        assert!(screen.contains("[compaction failed]"), "{screen}");
        assert!(screen.contains("Saved; compaction failed"), "{screen}");

        // Turn 2: custom compaction without metadata.compaction.tokens_before still reports compacted.
        let begun_custom = controller
            .test_db()
            .begin_turn(
                &session.id,
                "Second question",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: None,
                },
                None,
            )
            .unwrap();
        let custom_compact = mf_chat::ConversationResult {
            status: "succeeded".into(),
            update: mf_chat::MessageUpdate::ReplaceContext {
                context_messages: vec![mf_chat::ChatMessage::System {
                    content: "Custom summary".into(),
                    metadata: None,
                }],
                display_messages: vec![mf_chat::ChatMessage::Assistant {
                    content: "Second answer".into(),
                    tool_calls: None,
                    metadata: None,
                }],
            },
            usages: serde_json::from_value(serde_json::json!([
                {"call_id": "main-2", "model": "fixture"},
                {"call_id": "compact-2", "model": "fixture", "attribution": {"purpose": "compaction"}}
            ]))
            .unwrap(),
            error: None,
            title: None,
        };
        let completion = controller
            .test_db()
            .complete_turn(begun_custom.invocation.clone(), custom_compact)
            .unwrap();
        view.event(
            ChatEvent::Submitted {
                session: session.clone(),
                invocation: begun_custom.invocation.clone(),
                prompt: "Second question".into(),
            },
            &controller,
        );
        view.event(
            finish(
                begun_custom.invocation,
                CompletionState::Committed(completion),
            ),
            &controller,
        );
        let screen = render(&view, 100, 30);
        assert!(screen.contains("[context compacted]"), "{screen}");
        assert!(screen.contains("Saved; context compacted"), "{screen}");

        // Reload both turns from storage and verify persisted compaction badges.
        let page = controller
            .test_db()
            .display_page(&session.id, 50, None)
            .unwrap();
        view.event(
            ChatEvent::Loaded {
                session,
                page,
                context_tokens: None,
            },
            &controller,
        );
        let loaded = render(&view, 100, 40);
        assert!(loaded.contains("[compaction failed]"), "{loaded}");
        assert!(loaded.contains("[context compacted]"), "{loaded}");
        controller.close().unwrap();
    }

    #[test]
    fn model_selector_popup_filters_selects_and_updates_header() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();
        view.supports_model_selection = true;
        view.active_model = Some("model-alpha".into());

        let initial = render(&view, 100, 30);
        assert!(initial.contains("New chat  ·  model-alpha"), "{initial}");
        assert!(initial.contains("Ctrl+L model"), "{initial}");

        // Open model selector via Ctrl+L.
        view.key(
            KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
            &controller,
        );
        assert!(view.mode == Mode::Models);
        let loading = render(&view, 100, 30);
        assert!(loading.contains("Select model"), "{loading}");
        assert!(loading.contains("Loading models..."), "{loading}");

        // Receive provider models and verify badges + current highlight.
        view.event(
            ChatEvent::Models(Ok(vec![
                mf_chat::ModelInfo {
                    id: "model-alpha".into(),
                    context_window: Some(128_000),
                    ..Default::default()
                },
                mf_chat::ModelInfo {
                    id: "model-beta".into(),
                    name: Some("Beta Fast".into()),
                    context_window: Some(64_000),
                    ..Default::default()
                },
            ])),
            &controller,
        );
        assert_eq!(view.selected, 0);
        let listed = render(&view, 100, 30);
        assert!(
            listed.contains("model-alpha (128.0k) [current]"),
            "{listed}"
        );
        assert!(listed.contains("model-beta (64.0k)"), "{listed}");

        // Type to filter by name/id, Esc clears filter first.
        for ch in "beta".chars() {
            view.key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &controller,
            );
        }
        let filtered = render(&view, 100, 30);
        assert!(filtered.contains("Select model — beta"), "{filtered}");
        assert!(filtered.contains("model-beta (64.0k)"), "{filtered}");
        assert!(!filtered.contains("model-alpha (128.0k)"), "{filtered}");

        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        assert!(view.mode == Mode::Models);
        assert!(view.model_filter.is_empty());

        // Move down to model-beta and apply with Enter.
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        assert!(view.mode == Mode::Input);
        view.event(
            ChatEvent::ModelSelected {
                model: Some("model-beta".into()),
                context_window: None,
                automatic: false,
                warning: None,
            },
            &controller,
        );
        let updated = render(&view, 100, 30);
        assert!(updated.contains("New chat  ·  model-beta"), "{updated}");
        assert!(updated.contains("Model set to model-beta"), "{updated}");

        // Switching model is blocked while a turn is running.
        view.running = true;
        view.key(
            KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
            &controller,
        );
        assert!(view.mode == Mode::Input);
        assert!(
            view.notice.contains("before switching model"),
            "{}",
            view.notice
        );
        controller.close().unwrap();
    }

    #[test]
    fn model_selector_handles_errors_empty_lists_navigation_unchanged_and_warnings() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();

        // Unsupported chatflow rejects Ctrl+L with a clear notice.
        view.supports_model_selection = false;
        view.key(
            KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
            &controller,
        );
        assert!(view.mode == Mode::Input);
        assert!(
            view.notice.contains("does not expose model selection"),
            "{}",
            view.notice
        );

        // Header shows selecting indicator while initial model discovery is in flight.
        view.supports_model_selection = true;
        view.loading_default_model = true;
        let loading_header = render(&view, 100, 30);
        assert!(
            loading_header.contains("selecting model..."),
            "{loading_header}"
        );

        // Open selector and cover provider error, empty list, filter/backspace/page navigation.
        view.key(
            KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
            &controller,
        );
        assert!(view.mode == Mode::Models);
        view.event(ChatEvent::Models(Err("network down".into())), &controller);
        let errored = render(&view, 100, 30);
        assert!(
            errored.contains("Could not load models: network down"),
            "{errored}"
        );
        // Pressing Enter with no models loaded is a safe no-op.
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        assert!(view.mode == Mode::Models);

        view.event(ChatEvent::Models(Ok(Vec::new())), &controller);
        let empty = render(&view, 100, 30);
        assert!(empty.contains("No models returned by provider"), "{empty}");

        view.active_model = Some("m1".into());
        view.event(
            ChatEvent::Models(Ok(vec![
                mf_chat::ModelInfo {
                    id: "m1".into(),
                    ..Default::default()
                },
                mf_chat::ModelInfo {
                    id: "m2".into(),
                    ..Default::default()
                },
                mf_chat::ModelInfo {
                    id: "m3".into(),
                    ..Default::default()
                },
            ])),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.selected, 2);
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.selected, 1);
        view.key(
            KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.selected, 0);

        // Non-matching filter shows empty-match message, Backspace trims filter.
        view.key(
            KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE),
            &controller,
        );
        let unmatched = render(&view, 100, 30);
        assert!(unmatched.contains("No matching models"), "{unmatched}");
        view.key(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            &controller,
        );
        assert!(view.model_filter.is_empty());

        // Choosing the already-active model reports unchanged without issuing a switch.
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        assert!(view.mode == Mode::Input);
        assert!(
            view.notice.contains("Model unchanged (m1)"),
            "{}",
            view.notice
        );

        // Esc in Mode::Models with empty filter closes the popup back to Input.
        view.key(
            KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
            &controller,
        );
        assert!(view.mode == Mode::Models);
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        assert!(view.mode == Mode::Input);

        // ModelSelected with persistence warning updates notice.
        view.event(
            ChatEvent::ModelSelected {
                model: Some("m2".into()),
                context_window: None,
                automatic: false,
                warning: Some("disk full".into()),
            },
            &controller,
        );
        assert!(
            view.notice.contains("preferences not saved: disk full"),
            "{}",
            view.notice
        );
        controller.close().unwrap();
    }

    #[test]
    fn header_renders_context_usage_percentage_colors_and_compaction_reset() {
        assert_eq!(format_context_window(512), "512");
        assert_eq!(format_context_window(4_096), "4.1k");
        assert_eq!(format_context_window(128_000), "128k");
        assert_eq!(format_context_window(500_000), "500k");
        assert_eq!(format_context_window(1_000_000), "1.0M");
        assert_eq!(format_context_window(12_000_000), "12M");

        assert_eq!(
            format_context_usage(Some(307_000), 500_000),
            ("61.4%/500k".into(), Color::DarkGray)
        );
        assert_eq!(
            format_context_usage(Some(375_000), 500_000),
            ("75.0%/500k".into(), Color::Yellow)
        );
        assert_eq!(
            format_context_usage(Some(460_000), 500_000),
            ("92.0%/500k".into(), Color::Red)
        );
        assert_eq!(
            format_context_usage(None, 500_000),
            ("?/500k".into(), Color::DarkGray)
        );

        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();

        // Model selected before window discovery starts without a window, then updates on
        // the matching ContextWindow event while ignoring stale models.
        view.supports_model_selection = true;
        view.event(
            ChatEvent::ModelSelected {
                model: Some("model-500k".into()),
                context_window: None,
                automatic: true,
                warning: None,
            },
            &controller,
        );
        assert_eq!(view.active_context_window, None);
        view.event(
            ChatEvent::ContextWindow {
                model: "other-model".into(),
                context_window: Some(32_000),
            },
            &controller,
        );
        assert_eq!(view.active_context_window, None);
        view.event(
            ChatEvent::ContextWindow {
                model: "model-500k".into(),
                context_window: Some(500_000),
            },
            &controller,
        );
        assert_eq!(view.active_context_window, Some(500_000));
        let initial = render(&view, 100, 30);
        assert!(
            initial.contains("New chat  ·  model-500k  ·  0.0%/500k"),
            "{initial}"
        );

        // Committed append turn updates context usage to 61.4%/500k.
        let invocation = Invocation::new("session-1");
        view.latest_invocation = Some(invocation.clone());
        let mut reply = mf_chat::ConversationResult::assistant("done");
        reply.usages = vec![mf_chat::CallUsage {
            attribution: None,
            started_at: None,
            timing: None,
            call_id: "c1".into(),
            node: None,
            model: "model-500k".into(),
            usage: Some(BTreeMap::from([("total_tokens".into(), 307_000)])),
            error: None,
        }];
        view.event(
            ChatEvent::Finished {
                invocation: invocation.clone(),
                resolution: Ok(mf_chat::contract::ReconciledCompletion {
                    state: CompletionState::Committed(mf_chat::Completion {
                        invocation: invocation.clone(),
                        result: reply,
                    }),
                    diagnostics: Vec::new(),
                }),
                status: None,
                stderr: String::new(),
                capture_error: None,
            },
            &controller,
        );
        let used = render(&view, 100, 30);
        assert!(used.contains("model-500k  ·  61.4%/500k"), "{used}");

        // Switching to a 1M model recomputes percentage immediately against the new window.
        view.event(
            ChatEvent::ModelSelected {
                model: Some("model-1m".into()),
                context_window: Some(1_000_000),
                automatic: false,
                warning: None,
            },
            &controller,
        );
        let switched = render(&view, 100, 30);
        assert!(switched.contains("model-1m  ·  30.7%/1.0M"), "{switched}");

        // Committed context replacement (compaction) clears stale usage to ?/1.0M.
        let replacement = mf_chat::ConversationResult {
            status: "succeeded".into(),
            update: mf_chat::MessageUpdate::ReplaceContext {
                display_messages: vec![mf_chat::ChatMessage::Assistant {
                    content: "after compact".into(),
                    tool_calls: None,
                    metadata: None,
                }],
                context_messages: vec![mf_chat::ChatMessage::Assistant {
                    content: "after compact".into(),
                    tool_calls: None,
                    metadata: None,
                }],
            },
            usages: Vec::new(),
            title: None,
            error: None,
        };
        let inv2 = Invocation::new("session-1");
        view.latest_invocation = Some(inv2.clone());
        view.event(
            ChatEvent::Finished {
                invocation: inv2.clone(),
                resolution: Ok(mf_chat::contract::ReconciledCompletion {
                    state: CompletionState::Committed(mf_chat::Completion {
                        invocation: inv2,
                        result: replacement,
                    }),
                    diagnostics: Vec::new(),
                }),
                status: None,
                stderr: String::new(),
                capture_error: None,
            },
            &controller,
        );
        let compacted = render(&view, 100, 30);
        assert!(compacted.contains("model-1m  ·  ?/1.0M"), "{compacted}");

        // Loaded session restores persisted context_tokens.
        let session = controller
            .test_db()
            .create_session("default", None, Some("Loaded chat".into()))
            .unwrap();
        let page = controller
            .test_db()
            .display_page(&session.id, 50, None)
            .unwrap();
        view.switch(Some(session.clone()));
        view.event(
            ChatEvent::Loaded {
                session,
                page,
                context_tokens: Some(750_000),
            },
            &controller,
        );
        let reloaded = render(&view, 100, 30);
        assert!(
            reloaded.contains("Loaded chat  ·  model-1m  ·  75.0%/1.0M"),
            "{reloaded}"
        );
        controller.close().unwrap();
    }

    #[test]
    fn continuous_scroll_loads_older_chunks_via_mouse_and_keys_and_stays_anchored_during_live_output()
     {
        let root = tempfile::tempdir().unwrap();
        let (launch, gate) = super::super::tests::live_launch(root.path(), "gated");
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let session = controller
            .test_db()
            .create_session("default", None, Some("Long chat".into()))
            .unwrap();
        for index in 0..60 {
            let started = controller
                .test_db()
                .begin_turn(
                    &session.id,
                    &format!("prompt-{index}"),
                    mf_chat::ModelIdentity {
                        profile: "default".into(),
                        model: None,
                    },
                    None,
                )
                .unwrap();
            controller
                .test_db()
                .complete_turn(
                    started.invocation,
                    mf_chat::ConversationResult::assistant(format!("reply-{index}")),
                )
                .unwrap();
        }
        let session = controller.test_db().session(&session.id).unwrap();
        view.switch(Some(session.clone()));
        view.load_latest(&controller);
        pump(&mut view, &controller, |v| !v.history.pages().is_empty());
        assert_eq!(view.history.pages()[0].range, 70..120);
        assert!(render(&view, 80, 24).contains("reply-59"));
        assert!(
            !view
                .actions()
                .iter()
                .any(|(_, label)| label.contains("Earlier"))
        );

        // Mouse wheel inside the transcript viewport scrolls up; outside does not.
        let viewport = view.transcript.borrow().viewport;
        assert!(!view.mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: viewport.x,
                row: viewport.y + viewport.height,
                modifiers: KeyModifiers::NONE,
            },
            &controller,
        ));
        assert_eq!(view.scroll.get(), 0);
        assert!(!view.mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: viewport.x,
                row: viewport.y,
                modifiers: KeyModifiers::NONE,
            },
            &controller,
        ));
        assert_eq!(view.scroll.get(), 3);
        assert!(!view.mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: viewport.x,
                row: viewport.y,
                modifiers: KeyModifiers::NONE,
            },
            &controller,
        ));
        assert_eq!(view.scroll.get(), 0);

        // Scroll across the first chunk boundary while idle without shifting visible rows.
        let before = page_up_to_gap(&mut view, &controller);
        read_visible_history(&mut view, &controller);
        let after = render(&view, 80, 24);
        assert_saved_rows_stay(&before, &after, "reply-");
        assert_eq!(view.history.pages()[0].range.start, 20);

        // Start a real running turn, scroll up into history, and queue a follow-up turn.
        view.editor.insert("hello");
        view.submit(&controller);
        assert_eq!(view.scroll.get(), 0);
        pump(&mut view, &controller, |v| v.running && v.active.is_some());

        // Scrolling past the top boundary still loads 0..20 while the turn worker is busy.
        let before_busy = page_up_to_gap(&mut view, &controller);
        read_visible_history(&mut view, &controller);
        let anchored = render(&view, 80, 24);
        assert_saved_rows_stay(&before_busy, &anchored, "reply-");
        assert_eq!(view.history.pages()[0].range.start, 0);
        assert!(view.scroll.get() > 0);
        assert!(!anchored.contains("provisional"));
        assert!(anchored.contains("reply-"), "{anchored}");

        // Queueing a follow-up while browsing does not pull the viewport down.
        view.editor.insert("hello");
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            &controller,
        );
        let pending = view.pending_inputs(&controller);
        assert_eq!(pending.next.len(), 1);
        let after_queue = render_with_pending(&view, 80, 24, &pending);
        assert!(after_queue.contains("Follow-up: hello"), "{after_queue}");
        assert_saved_rows_stay(
            &anchored
                .lines()
                .take(anchored.lines().count() - 7)
                .collect::<Vec<_>>()
                .join("\n"),
            &after_queue,
            "reply-",
        );

        // Incoming live preview leaves the reader anchored on the exact same rows.
        pump(&mut view, &controller, |v| !v.preview.segments.is_empty());
        let during_preview = render(&view, 80, 24);
        assert!(view.scroll.get() > 0);
        assert_saved_rows_stay(&anchored, &during_preview, "reply-");

        // Release the gate so both the running turn and the queued turn commit and reload.
        std::fs::write(&gate, "release").unwrap();
        pump(&mut view, &controller, |v| {
            !v.running
                && v.pending.is_none()
                && v.active.is_none()
                && v.history.pages().last().is_some_and(|p| p.range.end >= 124)
        });
        let after_settled = render(&view, 80, 24);
        assert!(view.scroll.get() > 0);
        assert_saved_rows_stay(&anchored, &after_settled, "reply-");
        assert!(!after_settled.contains("canonical"));

        // End in browse mode jumps straight back to the latest committed messages.
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        view.key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE), &controller);
        assert_eq!(view.scroll.get(), 0);
        let latest = render(&view, 80, 24);
        assert!(latest.contains("canonical"), "{latest}");
        controller.close().unwrap();
    }

    #[test]
    fn latest_failed_turn_stays_retryable_when_scrolled_up() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let session = controller
            .test_db()
            .create_session("default", None, Some("Failed tail".into()))
            .unwrap();
        for index in 0..10 {
            let started = controller
                .test_db()
                .begin_turn(
                    &session.id,
                    &format!("prompt-{index}"),
                    mf_chat::ModelIdentity {
                        profile: "default".into(),
                        model: None,
                    },
                    None,
                )
                .unwrap();
            if index == 9 {
                controller
                    .test_db()
                    .fail_turn(started.invocation, "failed", "tail failure")
                    .unwrap();
            } else {
                controller
                    .test_db()
                    .complete_turn(
                        started.invocation,
                        mf_chat::ConversationResult::assistant(format!("reply-{index}")),
                    )
                    .unwrap();
            }
        }
        let session = controller.test_db().session(&session.id).unwrap();
        view.switch(Some(session));
        view.load_latest(&controller);
        pump(&mut view, &controller, |v| !v.history.pages().is_empty());
        let _ = render(&view, 80, 20);
        view.key(
            KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
            &controller,
        );
        let _ = render(&view, 80, 20);
        assert!(view.scroll.get() > 0);
        assert!(view.retry_turn().is_some());
        choose(&mut view, &controller, Action::Retry);
        assert_eq!(view.scroll.get(), 0);
        controller.cancel();
        controller.close().unwrap();
    }

    fn mouse_event(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn render_in(view: &ChatView, area: Rect, pending: &PendingInputs) -> String {
        let mut terminal = Terminal::with_options(
            TestBackend::new(area.right(), area.bottom()),
            TerminalOptions {
                viewport: Viewport::Fixed(area),
            },
        )
        .unwrap();
        terminal.draw(|frame| view.render(frame, pending)).unwrap();
        let buffer = terminal.backend().buffer();
        (area.y..area.bottom())
            .map(|y| {
                (area.x..area.right())
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn mouse_chat_bounds_follow_rendered_layout_splits_and_resize() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();
        let invocation = Invocation::new("session-1");
        view.active = Some(ActivePrompt {
            invocation: invocation.clone(),
            text: "running prompt".into(),
            placement: UserPlacement::Prompt,
        });
        let mut next = mf_chat::NextTurnQueue::<Arc<str>>::new(invocation);
        next.enqueue(Arc::from("follow up")).unwrap();
        let pending = PendingInputs {
            steering: Vec::new(),
            next: next.pending().map(|(_, text)| Arc::clone(text)).collect(),
        };

        // Nonzero origin with horizontal Flow split and a pending queue strip.
        let area = Rect::new(7, 3, 130, 24);
        let _ = render_in(&view, area, &pending);
        let viewport = view.transcript.borrow().viewport;
        let editor = view.mouse_layout.get().editor;
        assert_eq!(viewport.x, area.x);
        assert_eq!(viewport.y, area.y + 1);
        assert!(viewport.right() < area.right());
        assert!(editor.y > viewport.bottom());
        assert_eq!(editor.bottom(), area.bottom() - 2);

        // Header, Flow panel, pending queue, editor, footer, and outside edges do not scroll.
        for (x, y) in [
            (area.x.saturating_sub(1), viewport.y),
            (area.x, area.y),
            (viewport.right(), viewport.y),
            (viewport.x, viewport.bottom()),
            (editor.x, editor.y),
            (area.x, area.bottom() - 1),
        ] {
            assert!(!view.mouse(mouse_event(MouseEventKind::ScrollUp, x, y), &controller));
            assert_eq!(view.scroll.get(), 0);
        }

        // Wheel inside transcript scrolls up/down and saturates cleanly at both ends.
        assert!(!view.mouse(
            mouse_event(MouseEventKind::ScrollDown, viewport.x, viewport.y),
            &controller,
        ));
        assert_eq!(view.scroll.get(), 0);
        assert!(!view.mouse(
            mouse_event(
                MouseEventKind::ScrollUp,
                viewport.right() - 1,
                viewport.bottom() - 1
            ),
            &controller,
        ));
        assert_eq!(view.scroll.get(), 3);
        view.scroll.set(usize::MAX);
        assert!(!view.mouse(
            mouse_event(MouseEventKind::ScrollUp, viewport.x, viewport.y),
            &controller,
        ));
        assert_eq!(view.scroll.get(), usize::MAX);
        view.scroll.set(3);

        // Inert events never disturb scroll or mode.
        for kind in [
            MouseEventKind::Moved,
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
            MouseEventKind::Down(MouseButton::Right),
            MouseEventKind::Down(MouseButton::Middle),
            MouseEventKind::ScrollLeft,
            MouseEventKind::ScrollRight,
        ] {
            assert!(!view.mouse(mouse_event(kind, viewport.x, viewport.y), &controller));
        }
        assert_eq!(view.scroll.get(), 3);
        assert_eq!(view.mode, Mode::Input);

        // Hiding execution and resizing updates the hitboxes immediately.
        view.show_execution = false;
        let resized = Rect::new(0, 0, 80, 20);
        let _ = render_in(&view, resized, &PendingInputs::default());
        let resized_viewport = view.transcript.borrow().viewport;
        assert_eq!(resized_viewport, Rect::new(0, 1, 80, 14));
        assert_eq!(view.mouse_layout.get().editor, Rect::new(0, 15, 80, 3));
        let before = view.scroll.get();
        assert!(!view.mouse(mouse_event(MouseEventKind::ScrollUp, 80, 1), &controller));
        assert_eq!(view.scroll.get(), before);
        assert!(!view.mouse(mouse_event(MouseEventKind::ScrollUp, 79, 1), &controller));
        assert_eq!(view.scroll.get(), before + 3);
        controller.close().unwrap();
    }

    #[test]
    fn mouse_clicks_tool_headers_to_toggle_in_place_without_jumping_viewport() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let session = controller
            .test_db()
            .create_session("default", None, Some("Tools".into()))
            .unwrap();
        let started = controller
            .test_db()
            .begin_turn(
                &session.id,
                "inspect files",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: None,
                },
                None,
            )
            .unwrap();
        let long_result = (0..24)
            .map(|i| format!("result-line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let messages = serde_json::from_value::<Vec<mf_chat::ChatMessage>>(serde_json::json!([
            {"role":"assistant","content":"Checking","tool_calls":[
                {"id":"call:arguments","name":"read","arguments":{"path":"src/lib.rs"}},
                {"id":"second","name":"search","arguments":{"query":"mouse"}}
            ]},
            {"role":"tool","tool_call_id":"call:arguments","content":long_result},
            {"role":"tool","tool_call_id":"second","content":"second-output"},
            {"role":"assistant","content":"Done checking."}
        ]))
        .unwrap();
        let turn_id = started.invocation.turn_id.clone();
        controller
            .test_db()
            .complete_turn(
                started.invocation,
                mf_chat::ConversationResult::append(messages),
            )
            .unwrap();
        let session = controller.test_db().session(&session.id).unwrap();
        view.switch(Some(session));
        view.load_latest(&controller);
        pump(&mut view, &controller, |v| !v.history.pages().is_empty());

        let area = Rect::new(4, 2, 90, 20);
        let screen = render_in(&view, area, &PendingInputs::default());
        let header_offset = row_of(&screen, "[+] Tool call read [call:arguments]");
        let header_row = area.y + header_offset as u16;
        let first_key = tool_key(&turn_id, "call:arguments");

        // Clicking a normal message row does not toggle tools or leave Input mode.
        let user_row = area.y + row_of(&screen, "inspect files") as u16;
        assert!(!view.mouse(
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                area.x + 2,
                user_row
            ),
            &controller,
        ));
        assert!(view.expanded_tools.is_empty());
        assert_eq!(view.focused_tool, None);
        assert_eq!(view.mode, Mode::Input);

        // Left-clicking the tool header focuses and expands it in place without jumping.
        assert!(!view.mouse(
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                area.x + 1,
                header_row
            ),
            &controller,
        ));
        assert_eq!(view.mode, Mode::Input);
        assert_eq!(view.focused_tool.as_deref(), Some(first_key.as_str()));
        assert!(view.expanded_tools.contains(&first_key));

        let expanded = render_in(&view, area, &PendingInputs::default());
        assert_eq!(
            row_of(&expanded, "[-] Tool call read [call:arguments]"),
            header_offset,
            "{expanded}"
        );
        assert!(expanded.contains("\"path\""), "{expanded}");
        assert!(expanded.contains("result-line-0"), "{expanded}");
        assert!(view.scroll.get() > 0);

        // Clicking inside the expanded tool body does not collapse the tool.
        let body_row = area.y + row_of(&expanded, "\"path\"") as u16;
        assert!(!view.mouse(
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                area.x + 2,
                body_row
            ),
            &controller,
        ));
        assert!(view.expanded_tools.contains(&first_key));

        // Clicking the same header row again collapses the tool and resumes tail-following.
        assert!(!view.mouse(
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                area.x + 1,
                header_row
            ),
            &controller,
        ));
        assert!(!view.expanded_tools.contains(&first_key));
        let collapsed = render_in(&view, area, &PendingInputs::default());
        assert_eq!(
            row_of(&collapsed, "[+] Tool call read [call:arguments]"),
            header_offset,
            "{collapsed}"
        );
        assert_eq!(view.scroll.get(), 0);

        // A wrapped tool header also toggles when clicked on its second visual row.
        let narrow = Rect::new(0, 0, 24, 20);
        let wrapped = render_in(&view, narrow, &PendingInputs::default());
        let first_line = row_of(&wrapped, "[+] Tool call read");
        assert!(
            wrapped
                .lines()
                .nth(first_line + 1)
                .is_some_and(|line| line.contains("arguments]")),
            "{wrapped}"
        );
        assert!(!view.mouse(
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                2,
                (first_line + 1) as u16,
            ),
            &controller,
        ));
        assert!(view.expanded_tools.contains(&first_key));

        // Toggling a tool header while already scrolled up keeps preceding rows stationary.
        view.expanded_tools.clear();
        let short = Rect::new(4, 2, 90, 14);
        let _ = render_in(&view, short, &PendingInputs::default());
        assert!(!view.mouse(
            mouse_event(MouseEventKind::ScrollUp, short.x, short.y + 1),
            &controller,
        ));
        let scrolled = render_in(&view, short, &PendingInputs::default());
        assert!(view.scroll.get() > 0);
        let top_before = scrolled.lines().nth(1).unwrap().to_owned();
        let scrolled_offset = row_of(&scrolled, "[+] Tool call read [call:arguments]");
        let scrolled_row = short.y + scrolled_offset as u16;
        assert!(!view.mouse(
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                short.x + 1,
                scrolled_row,
            ),
            &controller,
        ));
        assert!(view.expanded_tools.contains(&first_key));
        let after_expand = render_in(&view, short, &PendingInputs::default());
        assert_eq!(after_expand.lines().nth(1).unwrap(), top_before);
        assert_eq!(
            row_of(&after_expand, "[-] Tool call read [call:arguments]"),
            scrolled_offset,
            "{after_expand}"
        );
        assert!(after_expand.contains("\"path\""), "{after_expand}");
        controller.close().unwrap();
    }

    #[test]
    fn mouse_clicks_editor_to_return_from_browse_mode_only() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();
        view.mode = Mode::Browse;

        let area = Rect::new(3, 2, 80, 20);
        let _ = render_in(&view, area, &PendingInputs::default());
        let editor = view.mouse_layout.get().editor;
        let viewport = view.transcript.borrow().viewport;

        // Clicking outside the editor or using non-left buttons keeps Browse mode.
        for (kind, x, y) in [
            (MouseEventKind::Down(MouseButton::Left), area.x, area.y),
            (
                MouseEventKind::Down(MouseButton::Left),
                viewport.x,
                viewport.y,
            ),
            (
                MouseEventKind::Down(MouseButton::Left),
                area.x,
                area.bottom() - 1,
            ),
            (MouseEventKind::Down(MouseButton::Right), editor.x, editor.y),
            (MouseEventKind::ScrollUp, editor.x, editor.y),
        ] {
            assert!(!view.mouse(mouse_event(kind, x, y), &controller));
            assert_eq!(view.mode, Mode::Browse);
        }

        // Left-clicking inside the editor returns to Input mode.
        assert!(!view.mouse(
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                editor.right() - 1,
                editor.bottom() - 1,
            ),
            &controller,
        ));
        assert_eq!(view.mode, Mode::Input);
        controller.close().unwrap();
    }

    #[test]
    fn mouse_popups_block_background_scroll_select_and_dismiss() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let first_session = controller
            .test_db()
            .create_session("default", None, Some("Alpha chat".into()))
            .unwrap();
        let second_session = controller
            .test_db()
            .create_session("default", None, Some("Beta chat".into()))
            .unwrap();
        let started = controller
            .test_db()
            .begin_turn(
                &first_session.id,
                "prompt",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: None,
                },
                None,
            )
            .unwrap();
        let messages = serde_json::from_value::<Vec<mf_chat::ChatMessage>>(serde_json::json!([
            {"role":"assistant","content":"","tool_calls":[
                {"id":"tool-1","name":"read","arguments":{"path":"a.rs"}}
            ]},
            {"role":"tool","tool_call_id":"tool-1","content":"ok"},
            {"role":"assistant","content":"Done"}
        ]))
        .unwrap();
        controller
            .test_db()
            .complete_turn(
                started.invocation,
                mf_chat::ConversationResult::append(messages),
            )
            .unwrap();
        let first_session = controller.test_db().session(&first_session.id).unwrap();
        view.switch(Some(first_session));
        view.load_latest(&controller);
        pump(&mut view, &controller, |v| !v.history.pages().is_empty());

        let area = Rect::new(5, 2, 90, 24);
        let background = render_in(&view, area, &PendingInputs::default());
        let tool_row = area.y + row_of(&background, "[+] Tool call read [tool-1]") as u16;

        // Open Commands popup: wheel outside does not scroll background or move selection.
        view.key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            &controller,
        );
        let _ = render_in(&view, area, &PendingInputs::default());
        let popup = view.mouse_layout.get().popup.unwrap();
        assert_eq!(popup.mode, Mode::Commands);
        assert!(!view.mouse(
            mouse_event(MouseEventKind::ScrollUp, area.x, area.y + 1),
            &controller,
        ));
        assert_eq!(view.scroll.get(), 0);
        assert_eq!(view.selected, 0);

        // Wheel inside popup moves selection and saturates at both ends.
        assert!(!view.mouse(
            mouse_event(MouseEventKind::ScrollUp, popup.area.x, popup.area.y),
            &controller,
        ));
        assert_eq!(view.selected, 0);
        let action_count = view.actions().len();
        for _ in 0..action_count + 3 {
            assert!(!view.mouse(
                mouse_event(MouseEventKind::ScrollDown, popup.area.x, popup.area.y),
                &controller,
            ));
        }
        assert_eq!(view.selected, action_count - 1);

        // Clicking border or trailing blank list row keeps popup open without acting.
        assert!(!view.mouse(
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                popup.area.x,
                popup.area.y
            ),
            &controller,
        ));
        assert_eq!(view.mode, Mode::Commands);
        assert!(!view.mouse(
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                popup.list.x,
                popup.list.y + action_count as u16,
            ),
            &controller,
        ));
        assert_eq!(view.mode, Mode::Commands);

        // Stale popup layout from a different mode is ignored before redraw.
        view.mode = Mode::Models;
        assert!(!view.mouse(
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                popup.list.x,
                popup.list.y
            ),
            &controller,
        ));
        assert_eq!(view.mode, Mode::Models);
        view.mode = Mode::Commands;

        // Clicking outside over a visible tool header dismisses popup without toggling the tool.
        assert!(!view.mouse(
            mouse_event(MouseEventKind::Down(MouseButton::Left), area.x, tool_row),
            &controller,
        ));
        assert_eq!(view.mode, Mode::Input);
        assert!(view.expanded_tools.is_empty());

        // Clicking ToggleExecution activates it; clicking Quit requests exit.
        view.key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            &controller,
        );
        let _ = render_in(&view, area, &PendingInputs::default());
        let popup = view.mouse_layout.get().popup.unwrap();
        let toggle_index = view
            .actions()
            .iter()
            .position(|(action, _)| *action == Action::ToggleExecution)
            .unwrap();
        assert!(!view.mouse(
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                popup.list.x,
                popup.list.y + toggle_index as u16,
            ),
            &controller,
        ));
        assert!(view.show_execution);
        assert_eq!(view.mode, Mode::Input);

        view.key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            &controller,
        );
        let _ = render_in(&view, area, &PendingInputs::default());
        let popup = view.mouse_layout.get().popup.unwrap();
        let quit_index = view
            .actions()
            .iter()
            .position(|(action, _)| *action == Action::Quit)
            .unwrap();
        assert!(view.mouse(
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                popup.list.x,
                popup.list.y + quit_index as u16,
            ),
            &controller,
        ));

        // Sessions popup: clicking a saved chat switches to it.
        view.act(Action::Switch, &controller);
        pump(&mut view, &controller, |v| v.sessions.is_some());
        let _ = render_in(&view, area, &PendingInputs::default());
        let popup = view.mouse_layout.get().popup.unwrap();
        let beta_index = view
            .sessions
            .as_ref()
            .unwrap()
            .sessions
            .iter()
            .position(|s| s.id == second_session.id)
            .unwrap();
        assert!(!view.mouse(
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                popup.list.x,
                popup.list.y + beta_index as u16,
            ),
            &controller,
        ));
        assert_eq!(view.mode, Mode::Input);
        assert_eq!(
            view.session.as_ref().map(|s| s.id.as_str()),
            Some(second_session.id.as_str())
        );

        // Models popup: scrolled list maps clicks through ListState::offset accurately.
        view.supports_model_selection = true;
        view.mode = Mode::Models;
        view.selected = 0;
        view.model_filter.clear();
        let models = (0..30)
            .map(|i| mf_chat::ModelInfo {
                id: format!("model-{i:02}"),
                ..Default::default()
            })
            .collect();
        view.event(ChatEvent::Models(Ok(models)), &controller);
        let small = Rect::new(2, 1, 60, 10);
        let _ = render_in(&view, small, &PendingInputs::default());
        let popup = view.mouse_layout.get().popup.unwrap();
        assert!(popup.list.height < 10);
        for _ in 0..15 {
            assert!(!view.mouse(
                mouse_event(MouseEventKind::ScrollDown, popup.area.x, popup.area.y),
                &controller,
            ));
        }
        assert_eq!(view.selected, 15);
        let scrolled_screen = render_in(&view, small, &PendingInputs::default());
        let popup = view.mouse_layout.get().popup.unwrap();
        assert!(popup.offset > 0);
        let target_offset = 1u16;
        let expected_index = popup.offset + usize::from(target_offset);
        let expected_id = format!("model-{expected_index:02}");
        let clicked_row = popup.list.y + target_offset;
        assert!(
            scrolled_screen
                .lines()
                .nth(usize::from(clicked_row - small.y))
                .is_some_and(|line| line.contains(&expected_id)),
            "{scrolled_screen}"
        );
        view.active_model = Some(expected_id.clone());
        assert!(!view.mouse(
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                popup.list.x + 2,
                clicked_row,
            ),
            &controller,
        ));
        assert_eq!(view.mode, Mode::Input);
        assert_eq!(view.notice, format!("Model unchanged ({expected_id})"));

        // Placeholder row in Models does not dismiss; clicking outside clears filter and closes.
        view.mode = Mode::Models;
        view.model_filter = "no-such-model".into();
        view.selected = 0;
        let _ = render_in(&view, small, &PendingInputs::default());
        let popup = view.mouse_layout.get().popup.unwrap();
        assert!(!view.mouse(
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                popup.list.x,
                popup.list.y
            ),
            &controller,
        ));
        assert_eq!(view.mode, Mode::Models);
        assert!(!view.mouse(
            mouse_event(MouseEventKind::Down(MouseButton::Left), small.x, small.y),
            &controller,
        ));
        assert_eq!(view.mode, Mode::Input);
        assert!(view.model_filter.is_empty());
        controller.close().unwrap();
    }

    #[test]
    fn mouse_in_inspect_mode_delegates_to_inspector() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let description = launch.runner.description().clone();
        let mut view = ChatView::new(&description).unwrap();
        let controller = ChatController::open(launch).unwrap();
        let reader = crate::receiver::ObservationReader::detached(
            description,
            mf_telemetry::identity::RunId::new(),
        )
        .unwrap();
        let area = Rect::new(0, 0, 40, 12);
        let mut terminal = Terminal::with_options(
            TestBackend::new(area.width, area.height),
            TerminalOptions {
                viewport: Viewport::Fixed(area),
            },
        )
        .unwrap();
        let capture = crate::run::CaptureView {
            stdout_open: false,
            stderr_open: false,
            stderr_tail: String::new(),
            stderr_dropped: 0,
            error: None,
        };
        view.mode = Mode::Inspect;
        let draw = |view: &mut ChatView, terminal: &mut Terminal<TestBackend>| {
            view.inspector
                .draw_observation(
                    terminal,
                    &reader,
                    &capture,
                    Duration::ZERO,
                    None,
                    crate::run::Presentation::Live,
                )
                .unwrap();
            let buffer = terminal.backend().buffer();
            (0..area.height)
                .map(|y| {
                    (0..area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let before = draw(&mut view, &mut terminal);
        // Mouse wheel inside the inspector graph canvas routes to inspector, not chat transcript.
        assert!(!view.mouse(mouse_event(MouseEventKind::ScrollDown, 5, 5), &controller));
        let after = draw(&mut view, &mut terminal);
        assert_ne!(before, after);
        assert_eq!(view.scroll.get(), 0);
        assert_eq!(view.mode, Mode::Inspect);
        controller.close().unwrap();
    }

    #[test]
    fn live_subagent_tree_renders_and_drills_down() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let session = controller
            .test_db()
            .create_session("default", None, Some("Live multi-agent".into()))
            .unwrap();
        let started = controller
            .test_db()
            .begin_turn(
                &session.id,
                "Draft spec",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: Some("chat-model".into()),
                },
                None,
            )
            .unwrap();
        view.switch(Some(session));
        view.latest_invocation = Some(started.invocation.clone());
        view.running = true;

        let mut cap = capture(controller.test_db(), &started.invocation);
        cap.apply(mf_chat::PreviewEvent {
            invocation: started.invocation.clone(),
            delta: mf_chat::PreviewDelta::ToolCall {
                delta: mf_chat::ToolCallDelta {
                    model_call_id: "root-m1".into(),
                    index: 0,
                    arguments: "{\"instruction\":\"add rule\"}".into(),
                    id: Some("call-draft".into()),
                    name: Some("spec_draft_agent".into()),
                },
            },
        })
        .unwrap();
        let parent_frame = mf_chat::AgentCallFrame {
            model_call_id: "root-m1".into(),
            tool_call_id: "call-draft".into(),
            name: "spec_draft_agent".into(),
        };
        let child_frame = mf_chat::AgentCallFrame {
            model_call_id: "draft-m1".into(),
            tool_call_id: "call-verify".into(),
            name: "verify_spec_branch".into(),
        };
        for env in [
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![parent_frame.clone()],
                event: mf_chat::SubAgentEvent::RunStarted {
                    data: mf_chat::SubAgentRunStarted {
                        agent_name: "spec_draft_agent".into(),
                        model: Some("lean-model".into()),
                        started_at: Some(1_000),
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![parent_frame.clone()],
                event: mf_chat::SubAgentEvent::Message {
                    data: mf_chat::SubAgentMessageCommitted {
                        message: serde_json::from_value(serde_json::json!({
                            "role": "assistant",
                            "content": "Checking branch",
                            "tool_calls": [{
                                "id": "call-verify",
                                "name": "verify_spec_branch",
                                "arguments": {"spec_branch": "spec/demo"}
                            }]
                        }))
                        .unwrap(),
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![parent_frame.clone(), child_frame.clone()],
                event: mf_chat::SubAgentEvent::RunStarted {
                    data: mf_chat::SubAgentRunStarted {
                        agent_name: "verify_spec_branch".into(),
                        model: Some("judge-model".into()),
                        started_at: Some(1_500),
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![parent_frame.clone()],
                event: mf_chat::SubAgentEvent::ToolOutput {
                    delta: mf_chat::ToolOutputUpdate {
                        context: mf_chat::ToolOutputContext {
                            model_call_id: "draft-m1".into(),
                            tool_call_id: "call-verify".into(),
                            name: "verify_spec_branch".into(),
                        },
                        value: "running lake build".into(),
                    },
                },
            },
        ] {
            cap.apply(mf_chat::PreviewEvent {
                invocation: started.invocation.clone(),
                delta: mf_chat::PreviewDelta::SubAgent { delta: env },
            })
            .unwrap();
        }
        view.replace_preview(cap.frame.clone());
        // Collapse first to verify compact live active preview line.
        let root_key = tool_key(&started.invocation.turn_id, "call-draft");
        view.expanded_tools.remove(&root_key);
        let collapsed = render(&view, 120, 24);
        assert!(
            collapsed.contains("[+] [Running] Tool call spec_draft_agent [call-draft] · sub-agent"),
            "{collapsed}"
        );
        assert!(
            collapsed.contains("active: verify_spec_branch — running lake build"),
            "{collapsed}"
        );

        // Expand inline to verify nested tree lines.
        view.expanded_tools.insert(root_key.clone());
        let expanded = render(&view, 120, 30);
        assert!(
            expanded.contains("Sub-agent spec_draft_agent [Running]"),
            "{expanded}"
        );
        assert!(expanded.contains("Checking branch"), "{expanded}");
        assert!(
            expanded.contains("[Running] verify_spec_branch · sub-agent"),
            "{expanded}"
        );

        // Enter Browse mode, focus spec_draft_agent, press Enter -> drills into Mode::SubAgent.
        view.mode = Mode::Browse;
        view.focused_tool = Some(root_key);
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.mode, Mode::SubAgent);
        let drill = render(&view, 120, 24);
        assert!(
            drill.contains("Sub-agent  /  spec_draft_agent  ·  Running · lean-model"),
            "{drill}"
        );
        assert!(drill.contains("Checking branch"), "{drill}");

        // Focus nested verify_spec_branch tool and drill deeper!
        view.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &controller);
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        let nested_drill = render(&view, 120, 24);
        assert!(
            nested_drill.contains(
                "Sub-agent  /  spec_draft_agent > verify_spec_branch  ·  Running · judge-model"
            ),
            "{nested_drill}"
        );

        // Esc pops back one level, second Esc returns to Mode::Browse.
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        assert_eq!(view.mode, Mode::SubAgent);
        assert_eq!(view.subagent_stack.len(), 1);
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        assert_eq!(view.mode, Mode::Browse);
        assert!(view.subagent_stack.is_empty());
        controller.close().unwrap();
    }

    #[test]
    fn persisted_subagent_turn_replays_lazily_and_navigates_nested_drilldown() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let session = controller
            .test_db()
            .create_session("default", None, Some("Saved multi-agent".into()))
            .unwrap();
        let started = controller
            .test_db()
            .begin_turn(
                &session.id,
                "Verify rules",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: Some("chat-model".into()),
                },
                None,
            )
            .unwrap();
        let parent_frame = mf_chat::AgentCallFrame {
            model_call_id: "root-m1".into(),
            tool_call_id: "call-draft".into(),
            name: "spec_draft_agent".into(),
        };
        let child_frame = mf_chat::AgentCallFrame {
            model_call_id: "draft-m1".into(),
            tool_call_id: "call-verify".into(),
            name: "verify_spec_branch".into(),
        };
        for env in [
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![parent_frame.clone()],
                event: mf_chat::SubAgentEvent::RunStarted {
                    data: mf_chat::SubAgentRunStarted {
                        agent_name: "spec_draft_agent".into(),
                        model: Some("lean-model".into()),
                        started_at: Some(1_000),
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![parent_frame.clone()],
                event: mf_chat::SubAgentEvent::Message {
                    data: mf_chat::SubAgentMessageCommitted {
                        message: serde_json::from_value(serde_json::json!({
                            "role": "assistant",
                            "content": "Drafted formal proof",
                            "tool_calls": [{
                                "id": "call-verify",
                                "name": "verify_spec_branch",
                                "arguments": {"spec_branch": "spec/demo"}
                            }]
                        }))
                        .unwrap(),
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![parent_frame.clone()],
                event: mf_chat::SubAgentEvent::Usage {
                    data: mf_chat::SubAgentUsageRecorded {
                        usage: serde_json::from_value(serde_json::json!({
                            "call_id": "draft-m1",
                            "model": "lean-model",
                            "usage": {"input_tokens": 1200, "output_tokens": 300, "total_tokens": 1500}
                        }))
                        .unwrap(),
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![parent_frame.clone(), child_frame.clone()],
                event: mf_chat::SubAgentEvent::RunStarted {
                    data: mf_chat::SubAgentRunStarted {
                        agent_name: "verify_spec_branch".into(),
                        model: Some("judge-model".into()),
                        started_at: Some(2_000),
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![parent_frame.clone(), child_frame.clone()],
                event: mf_chat::SubAgentEvent::Message {
                    data: mf_chat::SubAgentMessageCommitted {
                        message: mf_chat::ChatMessage::Assistant {
                            content: "All checks green".into(),
                            tool_calls: None,
                            metadata: None,
                        },
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![parent_frame.clone(), child_frame.clone()],
                event: mf_chat::SubAgentEvent::Usage {
                    data: mf_chat::SubAgentUsageRecorded {
                        usage: serde_json::from_value(serde_json::json!({
                            "call_id": "verify-m1",
                            "model": "judge-model",
                            "usage": {"input_tokens": 500, "output_tokens": 100, "total_tokens": 600}
                        }))
                        .unwrap(),
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![parent_frame.clone(), child_frame],
                event: mf_chat::SubAgentEvent::RunFinished {
                    data: mf_chat::SubAgentRunFinished {
                        status: "succeeded".into(),
                        error: None,
                        finished_at: Some(2_800),
                        duration_ms: Some(800),
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![parent_frame],
                event: mf_chat::SubAgentEvent::RunFinished {
                    data: mf_chat::SubAgentRunFinished {
                        status: "succeeded".into(),
                        error: None,
                        finished_at: Some(4_200),
                        duration_ms: Some(3_200),
                    },
                },
            },
        ] {
            controller
                .test_db()
                .record_subagent_event(&started.invocation, &env)
                .unwrap();
        }
        let messages: Vec<mf_chat::ChatMessage> = serde_json::from_value(serde_json::json!([
            {
                "role": "assistant",
                "content": "Running draft",
                "tool_calls": [{
                    "id": "call-draft",
                    "name": "spec_draft_agent",
                    "arguments": {"instruction": "add rule"}
                }]
            },
            {"role": "tool", "tool_call_id": "call-draft", "content": "{\"ok\":true}"},
            {"role": "assistant", "content": "Finished!"}
        ]))
        .unwrap();
        let mut reply = mf_chat::ConversationResult::append(messages);
        reply.usages = vec![
            serde_json::from_value(serde_json::json!({
                "call_id": "root-m1",
                "model": "chat-model",
                "timing": {"elapsed_us": 2_000_000, "first_token_us": 500_000},
                "usage": {"input_tokens": 1000, "output_tokens": 100, "total_tokens": 1100}
            }))
            .unwrap(),
        ];
        controller
            .test_db()
            .complete_turn(started.invocation.clone(), reply)
            .unwrap();

        let reloaded = controller.test_db().session(&session.id).unwrap();
        view.switch(Some(reloaded));
        view.load_latest(&controller);
        pump(&mut view, &controller, |v| !v.history.pages().is_empty());

        let summary_screen = render(&view, 120, 24);
        assert!(
            summary_screen.contains("[+] [Succeeded 3.2s] Tool call spec_draft_agent [call-draft] · sub-agent (1 tool · 1 child · 1500 tok)"),
            "{summary_screen}"
        );
        assert!(
            summary_screen.contains("Sub-agents: 2 runs, 2100 tok"),
            "{summary_screen}"
        );

        // Expand persisted tool and wait for lazy SubAgentCache load.
        let key = tool_key(&started.invocation.turn_id, "call-draft");
        view.expanded_tools.insert(key.clone());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            view.request_visible_history(&controller);
            let _ = view.subagent_cache.poll().unwrap();
            let expanded = render(&view, 120, 32);
            if expanded.contains("Drafted formal proof")
                && expanded.contains("[Succeeded 800ms] verify_spec_branch")
                && expanded.contains("All checks green")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for lazy subagent cache:\n{expanded}"
            );
            thread::sleep(Duration::from_millis(10));
        }

        // Open Mode::SubAgent drill-down and navigate into verify_spec_branch.
        view.mode = Mode::Browse;
        view.focused_tool = Some(key);
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.mode, Mode::SubAgent);
        let drill = render(&view, 120, 24);
        assert!(
            drill.contains("Sub-agent  /  spec_draft_agent  ·  Succeeded · lean-model"),
            "{drill}"
        );
        assert!(drill.contains("Drafted formal proof"), "{drill}");

        view.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &controller);
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            view.request_visible_history(&controller);
            let _ = view.subagent_cache.poll().unwrap();
            let nested = render(&view, 120, 24);
            if nested.contains("Sub-agent  /  spec_draft_agent > verify_spec_branch")
                && nested.contains("All checks green")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for nested subagent drill-down:\n{nested}"
            );
            thread::sleep(Duration::from_millis(10));
        }
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        assert_eq!(view.mode, Mode::Browse);
        controller.close().unwrap();
    }

    #[test]
    fn final_tool_call_subagent_renders_final_marker_and_arguments_preview() {
        let mut live_lines = Vec::new();
        let frame = mf_chat::AgentCallFrame {
            model_call_id: "root-m1".into(),
            tool_call_id: "call-submitter".into(),
            name: "submitter".into(),
        };
        let key = mf_chat::subagent::call_path_key(std::slice::from_ref(&frame)).unwrap();
        let run = preview::LiveSubAgentRun {
            call_path: vec![frame],
            call_path_key: key.clone(),
            parent_call_path_key: None,
            parent_tool_call_id: "call-submitter".into(),
            agent_name: "submitter".into(),
            model: Some("judge".into()),
            state: "succeeded".into(),
            started_at: Some(1_000),
            finished_at: Some(1_500),
            duration_ms: Some(500),
            error: None,
            messages: vec![
                serde_json::from_value(serde_json::json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "tc-final",
                        "name": "submit_verdict",
                        "arguments": {"approved": true}
                    }]
                }))
                .unwrap(),
            ],
            active_text: String::new(),
            active_tool_name: None,
            active_tool_output: None,
            assistant_rounds: 1,
            tool_call_count: 1,
            input_tokens: 40,
            output_tokens: 10,
            total_tokens: 50,
            llm_calls: 1,
        };
        let mut runs = BTreeMap::new();
        runs.insert(key.clone(), run);
        let order = vec![key.clone()];
        push_live_subagent_lines(&mut live_lines, &runs[&key], &runs, &order, "", 1);
        let rendered: String = live_lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("Tool submit_verdict [tc-final] (final)"),
            "{rendered}"
        );
        assert!(rendered.contains("approved"), "{rendered}");
    }

    #[test]
    fn subagent_ui_covers_navigation_mouse_streaming_errors_drafts_and_truncation() {
        // 1. Formatting & truncation helpers across edge cases.
        assert_eq!(format_duration_ms(65_000), "1m05s");
        assert_eq!(truncate_inline("abcdefghij", 5), "abcd…");
        assert_eq!(subagent_state_label("failed"), "Failed");
        assert_eq!(subagent_state_label("cancelled"), "Cancelled");
        assert_eq!(subagent_state_label("interrupted"), "Interrupted");
        assert_eq!(subagent_state_label("other"), "Unknown");
        let mut trunc_lines = Vec::new();
        push_indented_text(
            &mut trunc_lines,
            "",
            "line1\nline2\nline3\nline4\nline5",
            Style::default(),
        );
        assert!(
            trunc_lines
                .iter()
                .any(|l| l.to_string().contains("Enter/o for full transcript"))
        );

        // 2. Live sub-agent with >3 messages, leaf tool with result bytes, active text/tool/output,
        //    error, nested child with duration, and full Mode::SubAgent keyboard + mouse interaction.
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let session = controller
            .test_db()
            .create_session("default", None, Some("Live edge cases".into()))
            .unwrap();
        let live_started = controller
            .test_db()
            .begin_turn(
                &session.id,
                "go",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: Some("chat-model".into()),
                },
                None,
            )
            .unwrap();
        view.switch(Some(session.clone()));
        view.latest_invocation = Some(live_started.invocation.clone());
        view.running = true;

        let mut cap = capture(controller.test_db(), &live_started.invocation);
        cap.apply(mf_chat::PreviewEvent {
            invocation: live_started.invocation.clone(),
            delta: mf_chat::PreviewDelta::ToolCall {
                delta: mf_chat::ToolCallDelta {
                    model_call_id: "root-m1".into(),
                    index: 0,
                    arguments: "{}".into(),
                    id: Some("call-worker".into()),
                    name: Some("worker".into()),
                },
            },
        })
        .unwrap();
        let parent_frame = mf_chat::AgentCallFrame {
            model_call_id: "root-m1".into(),
            tool_call_id: "call-worker".into(),
            name: "worker".into(),
        };
        let child_frame = mf_chat::AgentCallFrame {
            model_call_id: "worker-m1".into(),
            tool_call_id: "call-sub".into(),
            name: "helper".into(),
        };
        let parent_key =
            mf_chat::subagent::call_path_key(std::slice::from_ref(&parent_frame)).unwrap();
        let child_key =
            mf_chat::subagent::call_path_key(&[parent_frame.clone(), child_frame.clone()]).unwrap();
        let mut subagents = BTreeMap::new();
        subagents.insert(
            parent_key.clone(),
            preview::LiveSubAgentRun {
                call_path: vec![parent_frame.clone()],
                call_path_key: parent_key.clone(),
                parent_call_path_key: None,
                parent_tool_call_id: "call-worker".into(),
                agent_name: "worker".into(),
                model: Some("model-a".into()),
                state: "running".into(),
                started_at: Some(1_000),
                finished_at: None,
                duration_ms: Some(1_250),
                error: Some("partial warning".into()),
                messages: vec![
                    mf_chat::ChatMessage::User {
                        content: "sub-task input".into(),
                        metadata: None,
                    },
                    mf_chat::ChatMessage::Assistant {
                        content: "round 1".into(),
                        tool_calls: None,
                        metadata: None,
                    },
                    mf_chat::ChatMessage::Assistant {
                        content: "round 2".into(),
                        tool_calls: None,
                        metadata: None,
                    },
                    serde_json::from_value(serde_json::json!({
                        "role": "assistant",
                        "content": "round 3 calling leaf and child",
                        "tool_calls": [
                            {"id": "tc-leaf", "name": "calc", "arguments": {"x": 1}},
                            {"id": "call-sub", "name": "helper", "arguments": {"y": 2}}
                        ]
                    }))
                    .unwrap(),
                    mf_chat::ChatMessage::ToolResult {
                        tool_call_id: "tc-leaf".into(),
                        content: "42".into(),
                        metadata: None,
                    },
                    mf_chat::ChatMessage::Assistant {
                        content: "round 4 summary".into(),
                        tool_calls: None,
                        metadata: None,
                    },
                ],
                active_text: "streaming live text...".into(),
                active_tool_name: Some("bash".into()),
                active_tool_output: Some("running command".into()),
                assistant_rounds: 4,
                tool_call_count: 2,
                input_tokens: 200,
                output_tokens: 50,
                total_tokens: 250,
                llm_calls: 4,
            },
        );
        subagents.insert(
            child_key.clone(),
            preview::LiveSubAgentRun {
                call_path: vec![parent_frame, child_frame],
                call_path_key: child_key.clone(),
                parent_call_path_key: Some(parent_key.clone()),
                parent_tool_call_id: "call-sub".into(),
                agent_name: "helper".into(),
                model: Some("model-b".into()),
                state: "succeeded".into(),
                started_at: Some(1_100),
                finished_at: Some(1_500),
                duration_ms: Some(400),
                error: None,
                messages: vec![mf_chat::ChatMessage::Assistant {
                    content: "helper done".into(),
                    tool_calls: None,
                    metadata: None,
                }],
                active_text: String::new(),
                active_tool_name: None,
                active_tool_output: None,
                assistant_rounds: 1,
                tool_call_count: 0,
                input_tokens: 30,
                output_tokens: 10,
                total_tokens: 40,
                llm_calls: 1,
            },
        );
        let order = vec![parent_key.clone(), child_key.clone()];
        let mut live_lines = Vec::new();
        push_live_subagent_lines(
            &mut live_lines,
            &subagents[&parent_key],
            &subagents,
            &order,
            "",
            1,
        );
        let live_text: String = live_lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(live_text.contains("1 earlier message"), "{live_text}");
        assert!(
            live_text.contains("Tool calc [tc-leaf]")
                && !live_text.contains("Tool calc [tc-leaf] (2 bytes)"),
            "{live_text}"
        );
        assert!(
            live_text.contains("[Succeeded 400ms] helper"),
            "{live_text}"
        );
        assert!(live_text.contains("Assistant (streaming)"), "{live_text}");
        assert!(live_text.contains("Active tool: bash"), "{live_text}");
        assert!(live_text.contains("Error: partial warning"), "{live_text}");

        // Collapsed live line for active tool + output vs active text only.
        let collapsed = ToolSubAgent::Live {
            run: &subagents[&parent_key],
            all_runs: &subagents,
            order: &order,
        }
        .collapsed_live_line()
        .unwrap()
        .to_string();
        assert!(
            collapsed.contains("active: bash — running command"),
            "{collapsed}"
        );

        // Attach to view and exercise Browse 'o' -> Mode::SubAgent keys & mouse!
        cap.frame.subagents = subagents;
        cap.frame.subagent_order = order;
        view.replace_preview(cap.frame.clone());
        let root_key = tool_key(&live_started.invocation.turn_id, "call-worker");
        view.expanded_tools.remove(&root_key);
        let main_screen = render(&view, 120, 24);
        assert!(main_screen.contains("active: bash"), "{main_screen}");

        // Open Mode::SubAgent via 'o' in Browse mode.
        view.mode = Mode::Browse;
        view.focused_tool = Some(root_key);
        view.key(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.mode, Mode::SubAgent);
        let drill = render(&view, 120, 32);
        assert!(drill.contains("250 tok"), "{drill}");
        assert!(drill.contains("Assistant (streaming)"), "{drill}");
        assert!(drill.contains("Active tool: bash"), "{drill}");
        assert!(drill.contains("Error: partial warning"), "{drill}");

        // Keyboard navigation & toggling in Mode::SubAgent.
        for key in [
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
        ] {
            view.key(key, &controller);
        }
        let _ = render(&view, 120, 32);

        // Mouse interactions in Mode::SubAgent (outside viewport, scroll up/down, left click on tool).
        let viewport = view.subagent_transcript.get_mut().viewport;
        view.mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            },
            &controller,
        );
        view.mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: viewport.x + 1,
                row: viewport.y + 1,
                modifiers: KeyModifiers::NONE,
            },
            &controller,
        );
        view.mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: viewport.x + 1,
                row: viewport.y + 1,
                modifiers: KeyModifiers::NONE,
            },
            &controller,
        );
        // Click every visible row in viewport so the tool-row toggle path is exercised.
        for row in viewport.y..viewport.y.saturating_add(viewport.height) {
            view.mouse(
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: viewport.x + 2,
                    row,
                    modifiers: KeyModifiers::NONE,
                },
                &controller,
            );
        }

        // Pop back to Browse.
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        assert_eq!(view.mode, Mode::Browse);

        // 3. Persisted sub-agent with unfinished drafts, user message, >3 assistant messages,
        //    leaf tool result bytes, error, loading state, and cache error state.
        controller
            .test_db()
            .complete_turn(
                live_started.invocation,
                mf_chat::ConversationResult::assistant("done"),
            )
            .unwrap();
        let started = controller
            .test_db()
            .begin_turn(
                &session.id,
                "persisted edge cases",
                mf_chat::ModelIdentity {
                    model: Some("chat".into()),
                    profile: "default".into(),
                },
                None,
            )
            .unwrap();
        let pf = mf_chat::AgentCallFrame {
            model_call_id: "pm1".into(),
            tool_call_id: "pt1".into(),
            name: "persisted_worker".into(),
        };
        for env in [
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![pf.clone()],
                event: mf_chat::SubAgentEvent::RunStarted {
                    data: mf_chat::SubAgentRunStarted {
                        agent_name: "persisted_worker".into(),
                        model: Some("pmodel".into()),
                        started_at: Some(1_000),
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![pf.clone()],
                event: mf_chat::SubAgentEvent::Message {
                    data: mf_chat::SubAgentMessageCommitted {
                        message: mf_chat::ChatMessage::User {
                            content: "sub prompt".into(),
                            metadata: None,
                        },
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![pf.clone()],
                event: mf_chat::SubAgentEvent::Message {
                    data: mf_chat::SubAgentMessageCommitted {
                        message: mf_chat::ChatMessage::Assistant {
                            content: "m1".into(),
                            tool_calls: None,
                            metadata: None,
                        },
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![pf.clone()],
                event: mf_chat::SubAgentEvent::Message {
                    data: mf_chat::SubAgentMessageCommitted {
                        message: mf_chat::ChatMessage::Assistant {
                            content: "m2".into(),
                            tool_calls: None,
                            metadata: None,
                        },
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![pf.clone()],
                event: mf_chat::SubAgentEvent::Message {
                    data: mf_chat::SubAgentMessageCommitted {
                        message: mf_chat::ChatMessage::Assistant {
                            content: "m3".into(),
                            tool_calls: None,
                            metadata: None,
                        },
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![pf.clone()],
                event: mf_chat::SubAgentEvent::Message {
                    data: mf_chat::SubAgentMessageCommitted {
                        message: serde_json::from_value(serde_json::json!({
                            "role": "assistant",
                            "content": "m4 calling tool",
                            "tool_calls": [{"id": "leaf-1", "name": "calc", "arguments": {"a": 1}}]
                        }))
                        .unwrap(),
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![pf.clone()],
                event: mf_chat::SubAgentEvent::Message {
                    data: mf_chat::SubAgentMessageCommitted {
                        message: mf_chat::ChatMessage::ToolResult {
                            tool_call_id: "leaf-1".into(),
                            content: "99".into(),
                            metadata: None,
                        },
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![pf.clone()],
                event: mf_chat::SubAgentEvent::Text {
                    delta: mf_chat::TextDelta {
                        model_call_id: "pm-draft".into(),
                        text: "unfinished text".into(),
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![pf.clone()],
                event: mf_chat::SubAgentEvent::ToolCall {
                    delta: mf_chat::ToolCallDelta {
                        model_call_id: "pm-draft".into(),
                        index: 0,
                        arguments: "{\"k\":1}".into(),
                        id: Some("draft-tc".into()),
                        name: Some("bash".into()),
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![pf.clone()],
                event: mf_chat::SubAgentEvent::ToolOutput {
                    delta: mf_chat::ToolOutputUpdate {
                        context: mf_chat::ToolOutputContext {
                            model_call_id: "pm-draft".into(),
                            tool_call_id: "draft-tc".into(),
                            name: "bash".into(),
                        },
                        value: "partial stdout".into(),
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![pf],
                event: mf_chat::SubAgentEvent::RunFinished {
                    data: mf_chat::SubAgentRunFinished {
                        status: "failed".into(),
                        error: Some("subagent failed".into()),
                        finished_at: Some(2_000),
                        duration_ms: Some(1_000),
                    },
                },
            },
        ] {
            controller
                .test_db()
                .record_subagent_event(&started.invocation, &env)
                .unwrap();
        }
        let runs = controller
            .test_db()
            .agent_run_tree(&started.invocation.turn_id)
            .unwrap();
        assert!(format_turn_subagent_footer(&runs, 40).is_some());

        // Render persisted subagent in loading state first.
        view.mode = Mode::SubAgent;
        view.subagent_stack = vec![SubAgentFocus::Persisted {
            run_id: runs[0].id.clone(),
            turn_id: started.invocation.turn_id.clone(),
            label: "persisted_worker".into(),
        }];
        let loading_screen = render(&view, 120, 24);
        assert!(
            loading_screen.contains("Loading sub-agent transcript..."),
            "{loading_screen}"
        );

        // Load persisted page into SubAgentCache and render both inline and drill-down views.
        view.subagent_cache
            .request(controller.test_db(), &runs[0].id)
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while view.subagent_cache.get(&runs[0].id).is_none() {
            let _ = view.subagent_cache.poll().unwrap();
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        let mut persisted_lines = Vec::new();
        push_persisted_subagent_lines(
            &mut persisted_lines,
            &runs[0],
            &runs,
            &view.subagent_cache,
            "",
            1,
        );
        let ptext: String = persisted_lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(ptext.contains("1 earlier message"), "{ptext}");
        assert!(
            ptext.contains("Tool calc [leaf-1]") && !ptext.contains("Tool calc [leaf-1] (2 bytes)"),
            "{ptext}"
        );
        assert!(ptext.contains("unfinished text"), "{ptext}");
        assert!(ptext.contains("Tool bash:"), "{ptext}");
        assert!(ptext.contains("Output bash:"), "{ptext}");
        assert!(ptext.contains("Error: subagent failed"), "{ptext}");

        let saved_drill = render(&view, 120, 32);
        assert!(saved_drill.contains("unfinished text"), "{saved_drill}");
        assert!(
            saved_drill.contains("Error: subagent failed"),
            "{saved_drill}"
        );

        // Render missing-run cache error state in both inline & drill-down views.
        let mut missing_summary = runs[0].clone();
        missing_summary.id = "missing-run".into();
        view.subagent_cache
            .request(controller.test_db(), "missing-run")
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while view.subagent_cache.error("missing-run").is_none() {
            let _ = view.subagent_cache.poll();
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        let mut err_lines = Vec::new();
        push_persisted_subagent_lines(
            &mut err_lines,
            &missing_summary,
            &[],
            &view.subagent_cache,
            "",
            1,
        );
        assert!(
            err_lines
                .iter()
                .any(|l| l.to_string().contains("Could not load transcript"))
        );
        view.subagent_stack = vec![SubAgentFocus::Persisted {
            run_id: "missing-run".into(),
            turn_id: started.invocation.turn_id,
            label: "missing".into(),
        }];
        let err_drill = render(&view, 120, 24);
        assert!(
            err_drill.contains("Could not load sub-agent transcript"),
            "{err_drill}"
        );
        controller.close().unwrap();
    }

    struct RecordingClipboard {
        copied: Arc<Mutex<Vec<String>>>,
        fail: bool,
    }

    impl RecordingClipboard {
        fn new() -> (Self, Arc<Mutex<Vec<String>>>) {
            let copied = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    copied: Arc::clone(&copied),
                    fail: false,
                },
                copied,
            )
        }

        fn failing() -> Self {
            Self {
                copied: Arc::new(Mutex::new(Vec::new())),
                fail: true,
            }
        }
    }

    impl Clipboard for RecordingClipboard {
        fn copy(&mut self, text: &str) -> Result<(), crate::clipboard::ClipboardError> {
            if self.fail {
                return Err(crate::clipboard::ClipboardError::Unavailable);
            }
            self.copied.lock().unwrap().push(text.to_owned());
            Ok(())
        }
    }

    #[test]
    fn copy_shortcuts_commands_message_focus_tools_and_mouse_headers_copy_verbatim() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let description = launch.runner.description().clone();
        let mut view = ChatView::new(&description).unwrap();
        view.show_execution = false;
        let (clipboard, copied) = RecordingClipboard::new();
        view.clipboard = Box::new(clipboard);
        let controller = ChatController::open(launch).unwrap();

        // Empty session: Ctrl+Y reports no message and command palette omits CopyLastReply.
        assert!(
            !view
                .actions()
                .iter()
                .any(|(action, _)| *action == Action::CopyLastReply)
        );
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &controller,
        );
        assert_eq!(view.notice, "No message to copy");
        assert!(copied.lock().unwrap().is_empty());
        // Empty Browse mode: '[' clears focus and Ctrl+Y reports no message.
        view.mode = Mode::Browse;
        view.key(
            KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE),
            &controller,
        );
        assert!(view.focused_message.is_none());
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &controller,
        );
        assert_eq!(view.notice, "No message to copy");
        view.copy_source("Empty message", &CopySource::Owned(String::new()));
        assert_eq!(view.notice, "Empty message is empty");
        view.mode = Mode::Input;

        // Populate a saved conversation with user prompt, tool call/result, and a long reply.
        let long_reply = "First paragraph with a very long line that would wrap across multiple terminal columns without injecting hard newlines: 0123456789abcdefghijklmnopqrstuvwxyz0123456789\n\n```rust\nfn main() {}\n```";
        let session = controller
            .test_db()
            .create_session("default", None, Some("Copy test".into()))
            .unwrap();
        let started = controller
            .test_db()
            .begin_turn(
                &session.id,
                "Please inspect main.rs",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: None,
                },
                None,
            )
            .unwrap();
        controller
            .test_db()
            .complete_turn(
                started.invocation,
                mf_chat::ConversationResult {
                    status: "succeeded".into(),
                    update: mf_chat::MessageUpdate::Append {
                        messages: vec![
                            serde_json::from_value(serde_json::json!({
                                "role": "assistant",
                                "content": "Reading the file now.",
                                "tool_calls": [{
                                    "id": "call-1",
                                    "name": "read",
                                    "arguments": {"path": "src/main.rs"}
                                }]
                            }))
                            .unwrap(),
                            mf_chat::ChatMessage::ToolResult {
                                tool_call_id: "call-1".into(),
                                content: "fn main() { println!(\"hi\"); }".into(),
                                metadata: None,
                            },
                            mf_chat::ChatMessage::Assistant {
                                content: long_reply.into(),
                                tool_calls: None,
                                metadata: None,
                            },
                        ],
                    },
                    usages: Vec::new(),
                    error: None,
                    title: None,
                },
            )
            .unwrap();

        view.switch(Some(session));
        view.load_latest(&controller);
        pump(&mut view, &controller, |v| !v.history.pages().is_empty());

        // Ctrl+Y in Input mode copies the latest Assistant reply verbatim (unwrapped).
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &controller,
        );
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some(long_reply)
        );
        assert!(
            view.notice.starts_with("Copied Assistant message ("),
            "{}",
            view.notice
        );

        // Command palette exposes CopyLastReply and triggers the same copy.
        assert!(
            view.actions()
                .iter()
                .any(|(action, _)| *action == Action::CopyLastReply)
        );
        view.act(Action::CopyLastReply, &controller);
        assert_eq!(copied.lock().unwrap().len(), 2);
        assert_eq!(copied.lock().unwrap()[1], long_reply);

        // Browse mode: '[' focuses latest message, '[' steps back to earlier Assistant and User.
        let _ = render(&view, 80, 24);
        view.mode = Mode::Browse;
        view.key(
            KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE),
            &controller,
        );
        let focused_last = view.focused_message.clone().unwrap();
        assert!(view.focused_tool.is_none());

        // Highlighted message header renders with REVERSED style.
        let mut backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| view.render(frame, &PendingInputs::default()))
            .unwrap();
        backend = terminal.backend().clone();
        let has_reversed_header = (0..24).any(|y| {
            let cell = backend.buffer().cell((0, y)).unwrap();
            cell.modifier.contains(Modifier::REVERSED) && cell.symbol() == "A"
        });
        assert!(
            has_reversed_header,
            "focused message header should be reversed"
        );

        // Step back twice to focus the User prompt ("Please inspect main.rs") and copy via Ctrl+Y.
        view.key(
            KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE),
            &controller,
        );
        assert_ne!(view.focused_message.as_deref(), Some(focused_last.as_str()));
        view.key(
            KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE),
            &controller,
        );
        let _ = render(&view, 80, 24);
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &controller,
        );
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("Please inspect main.rs")
        );
        assert!(
            view.notice.starts_with("Copied You message ("),
            "{}",
            view.notice
        );

        // Step forward with ']' to the first Assistant message and yank.
        view.key(
            KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("Reading the file now.")
        );

        // Focusing a tool with 'j' clears message focus, and 'y' copies the tool result.
        view.key(
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
            &controller,
        );
        assert!(view.focused_message.is_none());
        assert!(view.focused_tool.is_some());
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("fn main() { println!(\"hi\"); }")
        );
        assert!(
            view.notice.starts_with("Copied Tool result ("),
            "{}",
            view.notice
        );

        // Mouse left-click on the "You" header copies that message without changing mode or scroll.
        view.mode = Mode::Input;
        view.scroll.set(0);
        let screen = render(&view, 80, 24);
        let you_row = screen
            .lines()
            .position(|line| line.trim_end() == "You")
            .unwrap() as u16;
        let body_row = you_row + 1;
        let before_count = copied.lock().unwrap().len();
        // Clicking the body does not trigger an unintended copy.
        view.mouse(
            mouse_event(MouseEventKind::Down(MouseButton::Left), 2, body_row),
            &controller,
        );
        view.mouse(
            mouse_event(MouseEventKind::Up(MouseButton::Left), 2, body_row),
            &controller,
        );
        assert_eq!(copied.lock().unwrap().len(), before_count);

        // Dragging across body text highlights a selection; right-click copies only the selection.
        view.mouse(
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, body_row),
            &controller,
        );
        view.mouse(
            mouse_event(MouseEventKind::Drag(MouseButton::Left), 5, body_row),
            &controller,
        );
        view.mouse(
            mouse_event(MouseEventKind::Up(MouseButton::Left), 5, body_row),
            &controller,
        );
        assert!(view.transcript.borrow().has_selection());
        view.mouse(
            mouse_event(MouseEventKind::Down(MouseButton::Right), 3, body_row),
            &controller,
        );
        assert_eq!(copied.lock().unwrap().len(), before_count + 1);
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("Please")
        );
        assert_eq!(view.notice, "Copied selection (6 chars)");

        // Ctrl+Y and idle Ctrl+C prioritize the active selection over whole-message copy.
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &controller,
        );
        assert_eq!(copied.lock().unwrap().len(), before_count + 2);
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("Please")
        );
        view.key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &controller,
        );
        assert_eq!(copied.lock().unwrap().len(), before_count + 3);
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("Please")
        );

        // First Esc clears selection without switching mode; second Esc switches to Browse.
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        assert!(!view.transcript.borrow().has_selection());
        assert_eq!(view.mode, Mode::Input);
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        assert_eq!(view.mode, Mode::Browse);

        // Browse mode: dragging past viewport edges auto-scrolls; 'y' copies selection;
        // first Esc clears selection, second Esc returns to Input.
        let vp = view.transcript.borrow().viewport;
        view.scroll.set(2);
        view.mouse(
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, body_row),
            &controller,
        );
        view.mouse(
            mouse_event(
                MouseEventKind::Drag(MouseButton::Left),
                2,
                vp.y.saturating_sub(1),
            ),
            &controller,
        );
        view.mouse(
            mouse_event(MouseEventKind::Drag(MouseButton::Left), 5, vp.bottom()),
            &controller,
        );
        view.mouse(
            mouse_event(MouseEventKind::Drag(MouseButton::Left), 5, body_row),
            &controller,
        );
        view.mouse(
            mouse_event(MouseEventKind::Up(MouseButton::Left), 5, body_row),
            &controller,
        );
        let browse_before = copied.lock().unwrap().len();
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(copied.lock().unwrap().len(), browse_before + 1);
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        assert!(!view.transcript.borrow().has_selection());
        assert_eq!(view.mode, Mode::Browse);
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        assert_eq!(view.mode, Mode::Input);

        // Clipboard failure during transcript selection copy surfaces an error notice.
        view.mouse(
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, body_row),
            &controller,
        );
        view.mouse(
            mouse_event(MouseEventKind::Drag(MouseButton::Left), 5, body_row),
            &controller,
        );
        view.mouse(
            mouse_event(MouseEventKind::Up(MouseButton::Left), 5, body_row),
            &controller,
        );
        let prev_clip =
            std::mem::replace(&mut view.clipboard, Box::new(RecordingClipboard::failing()));
        assert!(view.copy_transcript_selection(false));
        assert!(
            view.notice.contains("Could not copy selection"),
            "{}",
            view.notice
        );
        view.clipboard = prev_clip;
        view.transcript.borrow_mut().clear_selection();

        // Clicking empty space below the last transcript row starts a clean drag without panicking.
        view.mouse(
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                0,
                vp.bottom().saturating_sub(1),
            ),
            &controller,
        );
        view.mouse(
            mouse_event(
                MouseEventKind::Up(MouseButton::Left),
                0,
                vp.bottom().saturating_sub(1),
            ),
            &controller,
        );

        // Mode::Inspect routes selection copy keys (Ctrl+C, Ctrl+Y, 'y', Esc) to ObservationView.
        let mut inspect_term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let inspect_reader = crate::receiver::ObservationReader::detached(
            description,
            mf_telemetry::identity::RunId::new(),
        )
        .unwrap();
        view.inspector
            .draw_observation(
                &mut inspect_term,
                &inspect_reader,
                &crate::run::CaptureView::default(),
                Duration::ZERO,
                None,
                crate::run::Presentation::Preview,
            )
            .unwrap();
        view.mode = Mode::Inspect;
        view.mouse(
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 22),
            &controller,
        );
        view.mouse(
            mouse_event(MouseEventKind::Drag(MouseButton::Left), 5, 22),
            &controller,
        );
        view.mouse(
            mouse_event(MouseEventKind::Up(MouseButton::Left), 5, 22),
            &controller,
        );
        assert!(!view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &controller,
        ));
        assert!(!view.key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &controller,
        ));
        assert!(!view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        ));
        assert!(!view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller));
        assert_eq!(view.mode, Mode::Inspect);
        view.mode = Mode::Input;
        view.scroll.set(0);

        let before_count = copied.lock().unwrap().len();
        // Clicking the role header copies the message verbatim.
        view.mouse(
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, you_row),
            &controller,
        );
        assert_eq!(copied.lock().unwrap().len(), before_count + 1);
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("Please inspect main.rs")
        );
        assert_eq!(view.mode, Mode::Input);
        assert_eq!(view.scroll.get(), 0);

        // Clipboard failure surfaces cleanly in the notice without panicking.
        view.clipboard = Box::new(RecordingClipboard::failing());
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &controller,
        );
        assert!(
            view.notice.contains("Could not copy Assistant message"),
            "{}",
            view.notice
        );

        controller.close().unwrap();
    }

    #[test]
    fn subagent_view_supports_keyboard_and_mouse_message_copy() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let (clipboard, copied) = RecordingClipboard::new();
        view.clipboard = Box::new(clipboard);
        let controller = ChatController::open(launch).unwrap();

        view.preview.subagent_order.push("sub-1".into());
        view.preview.subagents.insert(
            "sub-1".into(),
            preview::LiveSubAgentRun {
                call_path: vec![mf_chat::AgentCallFrame {
                    model_call_id: "root-m1".into(),
                    tool_call_id: "call-sub".into(),
                    name: "researcher".into(),
                }],
                call_path_key: "sub-1".into(),
                parent_call_path_key: None,
                parent_tool_call_id: "call-sub".into(),
                agent_name: "researcher".into(),
                state: "running".into(),
                model: Some("fixture-model".into()),
                started_at: Some(1_000),
                finished_at: None,
                input_tokens: 60,
                output_tokens: 40,
                total_tokens: 100,
                duration_ms: Some(250),
                assistant_rounds: 1,
                tool_call_count: 1,
                llm_calls: 1,
                messages: vec![
                    mf_chat::ChatMessage::User {
                        content: "Investigate bug".into(),
                        metadata: None,
                    },
                    mf_chat::ChatMessage::Assistant {
                        content: "Found root cause in parser.".into(),
                        tool_calls: None,
                        metadata: None,
                    },
                ],
                active_text: "Writing summary now".into(),
                active_tool_name: None,
                active_tool_output: None,
                error: None,
            },
        );
        view.subagent_stack = vec![SubAgentFocus::Live {
            call_path_key: "sub-1".into(),
            label: "researcher".into(),
        }];
        view.mode = Mode::SubAgent;

        let initial = render(&view, 100, 24);
        assert!(initial.contains("y copy"), "{initial}");

        // Ctrl+Y in SubAgent mode copies the latest Assistant message (streaming text).
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &controller,
        );
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("Writing summary now")
        );
        let after_copy = render(&view, 100, 24);
        assert!(
            after_copy.contains("Copied Assistant message"),
            "{after_copy}"
        );

        // '[' focuses latest (streaming), render reversed header, '[' focuses earlier, ']' wraps back.
        view.key(
            KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE),
            &controller,
        );
        let _ = render(&view, 100, 24);
        view.key(
            KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("Found root cause in parser.")
        );
        view.key(
            KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("Writing summary now")
        );

        // Mouse left-click on "You" header inside SubAgent view copies the user prompt.
        let screen = render(&view, 100, 24);
        let you_row = screen
            .lines()
            .position(|line| line.trim_end() == "You")
            .unwrap() as u16;
        view.mouse(
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, you_row),
            &controller,
        );
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("Investigate bug")
        );

        // Drag-selecting sub-agent body text, edge auto-scroll, right-click copy, Ctrl+C/y/Esc.
        let sub_body_row = you_row + 1;
        let sub_vp = view.subagent_transcript.borrow().viewport;
        view.subagent_scroll.set(2);
        view.mouse(
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, sub_body_row),
            &controller,
        );
        view.mouse(
            mouse_event(
                MouseEventKind::Drag(MouseButton::Left),
                3,
                sub_vp.y.saturating_sub(1),
            ),
            &controller,
        );
        view.mouse(
            mouse_event(MouseEventKind::Drag(MouseButton::Left), 3, sub_vp.bottom()),
            &controller,
        );
        view.mouse(
            mouse_event(MouseEventKind::Drag(MouseButton::Left), 10, sub_body_row),
            &controller,
        );
        view.mouse(
            mouse_event(MouseEventKind::Up(MouseButton::Left), 10, sub_body_row),
            &controller,
        );
        assert!(view.subagent_transcript.borrow().has_selection());
        let sub_before = copied.lock().unwrap().len();
        view.mouse(
            mouse_event(MouseEventKind::Down(MouseButton::Right), 4, sub_body_row),
            &controller,
        );
        assert_eq!(copied.lock().unwrap().len(), sub_before + 1);
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("Investigate")
        );
        view.key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &controller,
        );
        assert_eq!(copied.lock().unwrap().len(), sub_before + 2);
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(copied.lock().unwrap().len(), sub_before + 3);
        // Esc clears sub-agent selection without popping Mode::SubAgent.
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        assert!(!view.subagent_transcript.borrow().has_selection());
        assert_eq!(view.mode, Mode::SubAgent);
        // Clicking outside sub-agent viewport (header row 0) clears selection cleanly.
        view.mouse(
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 0),
            &controller,
        );
        // Clicking empty bottom area inside sub-agent viewport starts/finishes safely.
        view.mouse(
            mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                0,
                sub_vp.bottom().saturating_sub(1),
            ),
            &controller,
        );
        view.mouse(
            mouse_event(
                MouseEventKind::Up(MouseButton::Left),
                0,
                sub_vp.bottom().saturating_sub(1),
            ),
            &controller,
        );

        // Live sub-agent tool copy (arguments when no result yet) and persisted sub-agent copy.
        view.preview
            .subagents
            .get_mut("sub-1")
            .unwrap()
            .messages
            .push(
                serde_json::from_value(serde_json::json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "sub-call-1",
                        "name": "grep",
                        "arguments": {"pattern": "parse"}
                    }]
                }))
                .unwrap(),
            );
        view.key(
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
            &controller,
        );
        assert!(view.subagent_focused_message.is_none());
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert!(copied.lock().unwrap().last().unwrap().contains("parse"));
        assert!(view.notice.starts_with("Copied Tool arguments ("));

        // Persisted sub-agent messages and tools copy cleanly too.
        let session = controller
            .test_db()
            .create_session("default", None, Some("Persisted subagent copy".into()))
            .unwrap();
        let started = controller
            .test_db()
            .begin_turn(
                &session.id,
                "delegate",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: None,
                },
                None,
            )
            .unwrap();
        let frame = mf_chat::AgentCallFrame {
            model_call_id: "root-m1".into(),
            tool_call_id: "parent-tc".into(),
            name: "reviewer".into(),
        };
        let path = vec![frame];
        for event in [
            mf_chat::SubAgentEvent::Message {
                data: mf_chat::SubAgentMessageCommitted {
                    message: mf_chat::ChatMessage::User {
                        content: "Review patch".into(),
                        metadata: None,
                    },
                },
            },
            mf_chat::SubAgentEvent::Message {
                data: mf_chat::SubAgentMessageCommitted {
                    message: serde_json::from_value(serde_json::json!({
                        "role": "assistant",
                        "content": "Looks solid overall.",
                        "tool_calls": [{
                            "id": "rev-tc-1",
                            "name": "read",
                            "arguments": {"path": "lib.rs"}
                        }]
                    }))
                    .unwrap(),
                },
            },
            mf_chat::SubAgentEvent::Message {
                data: mf_chat::SubAgentMessageCommitted {
                    message: mf_chat::ChatMessage::ToolResult {
                        tool_call_id: "rev-tc-1".into(),
                        content: "pub fn ok() {}".into(),
                        metadata: None,
                    },
                },
            },
            mf_chat::SubAgentEvent::RunFinished {
                data: mf_chat::SubAgentRunFinished {
                    status: "succeeded".into(),
                    error: None,
                    finished_at: Some(2_000),
                    duration_ms: Some(120),
                },
            },
        ] {
            controller
                .test_db()
                .record_subagent_event(
                    &started.invocation,
                    &mf_chat::SubAgentEventEnvelope {
                        call_path: path.clone(),
                        event,
                    },
                )
                .unwrap();
        }
        let runs = controller
            .test_db()
            .agent_run_tree(&started.invocation.turn_id)
            .unwrap();
        let run_id = runs[0].id.clone();
        view.subagent_cache
            .request(controller.test_db(), &run_id)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while view.subagent_cache.get(&run_id).is_none() {
            view.subagent_cache.poll().unwrap();
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        view.subagent_stack = vec![SubAgentFocus::Persisted {
            run_id,
            turn_id: started.invocation.turn_id,
            label: "reviewer".into(),
        }];
        view.subagent_focused = None;
        view.subagent_focused_message = None;
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("Looks solid overall.")
        );
        view.key(
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("pub fn ok() {}")
        );

        // Empty sub-agent stack reports no message to copy.
        view.subagent_stack.clear();
        view.subagent_focused = None;
        view.subagent_focused_message = None;
        view.key(
            KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE),
            &controller,
        );
        assert!(view.subagent_focused_message.is_none());
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.notice, "No message to copy");

        controller.close().unwrap();
    }

    #[test]
    fn copy_handles_live_previews_active_prompts_uncommitted_replies_and_system_messages() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let (clipboard, copied) = RecordingClipboard::new();
        view.clipboard = Box::new(clipboard);
        let controller = ChatController::open(launch).unwrap();

        let (_dir, db, invocation) = preview_turn();
        view.latest_invocation = Some(invocation.clone());
        view.active = Some(ActivePrompt {
            invocation: invocation.clone(),
            text: "Active unsaved question".into(),
            placement: UserPlacement::Prompt,
        });
        view.running = true;

        // With only an active prompt, focus and render it, then Ctrl+Y copies it.
        view.mode = Mode::Browse;
        view.key(
            KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE),
            &controller,
        );
        let _ = render(&view, 80, 24);
        view.mode = Mode::Input;
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &controller,
        );
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("Active unsaved question")
        );

        // Live streaming preview with assistant text + tool output + arguments-only tool call.
        let mut preview = capture(&db, &invocation);
        for delta in [
            mf_chat::PreviewDelta::Text {
                delta: mf_chat::TextDelta {
                    model_call_id: "m1".into(),
                    text: "Streaming answer...".into(),
                },
            },
            mf_chat::PreviewDelta::ToolOutput {
                delta: mf_chat::ToolOutputUpdate {
                    context: mf_chat::ToolOutputContext {
                        model_call_id: "m1".into(),
                        tool_call_id: "tc-out".into(),
                        name: "bash".into(),
                    },
                    value: "cargo test ok".into(),
                },
            },
            mf_chat::PreviewDelta::ToolCall {
                delta: mf_chat::ToolCallDelta {
                    model_call_id: "m1".into(),
                    index: 1,
                    id: Some("tc-args".into()),
                    name: Some("read".into()),
                    arguments: "{\"path\":\"Cargo.toml\"}".into(),
                },
            },
        ] {
            preview
                .apply(mf_chat::PreviewEvent {
                    invocation: invocation.clone(),
                    delta,
                })
                .unwrap();
        }
        view.preview = preview.frame;

        // Ctrl+Y now prefers the streaming Assistant preview.
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &controller,
        );
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("Streaming answer...")
        );

        // Focusing live tools copies streaming output or arguments.
        view.mode = Mode::Browse;
        view.key(
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("{\"path\":\"Cargo.toml\"}")
        );
        assert!(view.notice.starts_with("Copied Tool arguments ("));
        view.key(
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("cargo test ok")
        );
        assert!(view.notice.starts_with("Copied Tool output ("));

        // Uncommitted reply with System, standalone ToolResult, and Assistant messages.
        view.running = false;
        let (staged, _) = display::stage(vec![
            mf_chat::ChatMessage::System {
                content: "System instruction".into(),
                metadata: None,
            },
            mf_chat::ChatMessage::ToolResult {
                tool_call_id: "standalone-tc".into(),
                content: "standalone tool output".into(),
                metadata: None,
            },
            mf_chat::ChatMessage::Assistant {
                content: "Uncommitted answer".into(),
                tool_calls: None,
                metadata: None,
            },
        ]);
        view.reply = Some(PresentedResult {
            messages: staged,
            usages: Vec::new(),
            status: Some("[not saved]".into()),
        });
        view.focused_tool = Some(tool_key(&invocation.turn_id, "standalone-tc"));
        view.focused_message = None;
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("standalone tool output")
        );
        view.focused_tool = None;
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("Uncommitted answer")
        );
        // '[' selects latest (Uncommitted answer), '[' again selects System instruction.
        view.key(
            KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("System instruction")
        );
        assert!(view.notice.starts_with("Copied System message ("));

        // Persisted unfinished turn drafts (text + tool output) are also copyable.
        let unfinished_session = controller
            .test_db()
            .create_session("default", None, Some("Unfinished copy".into()))
            .unwrap();
        let started = controller
            .test_db()
            .begin_turn(
                &unfinished_session.id,
                "Interrupted prompt",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: None,
                },
                None,
            )
            .unwrap();
        let mut unfinished_capture = capture(controller.test_db(), &started.invocation);
        for delta in [
            mf_chat::PreviewDelta::Text {
                delta: mf_chat::TextDelta {
                    model_call_id: "m-unfinished".into(),
                    text: "Partial interrupted reply".into(),
                },
            },
            mf_chat::PreviewDelta::ToolOutput {
                delta: mf_chat::ToolOutputUpdate {
                    context: mf_chat::ToolOutputContext {
                        model_call_id: "m-unfinished".into(),
                        tool_call_id: "tc-unfinished".into(),
                        name: "bash".into(),
                    },
                    value: "partial tool output".into(),
                },
            },
        ] {
            unfinished_capture
                .apply(mf_chat::PreviewEvent {
                    invocation: started.invocation.clone(),
                    delta,
                })
                .unwrap();
        }
        controller
            .test_db()
            .fail_turn(started.invocation, "interrupted", "interrupted")
            .unwrap();
        view.switch(Some(unfinished_session));
        view.load_latest(&controller);
        pump(&mut view, &controller, |v| !v.history.pages().is_empty());
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &controller,
        );
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("Partial interrupted reply")
        );
        view.mode = Mode::Browse;
        view.key(
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(
            copied.lock().unwrap().last().map(String::as_str),
            Some("partial tool output")
        );

        controller.close().unwrap();
    }

    #[test]
    fn slash_reload_and_command_palette_reload_when_idle_and_queue_while_running() {
        assert!(matches!(
            parse_slash_command("/reload"),
            Some(SlashCommand::Reload)
        ));
        assert!(matches!(
            parse_slash_command("  /reload  "),
            Some(SlashCommand::Reload)
        ));
        assert!(matches!(
            parse_slash_command("/reload extra"),
            Some(SlashCommand::Invalid(_))
        ));
        assert!(parse_slash_command("/etc/hosts").is_none());
        assert!(parse_slash_command("/reload\nsecond line").is_none());

        let root = tempfile::tempdir().unwrap();
        let worker_path = root.path().join("worker");
        let gate = root.path().join("gate");
        let mut manifest_v1 = crate::test_support::sample_manifest();
        manifest_v1.definition = serde_json::from_value(serde_json::json!({
            "version": "2026-10-03",
            "dependencies": {},
            "nodes": [{"id": "start", "kind": "builtin.llm", "config": {"model": "fixture"}}],
            "outputs": [{"name": "append", "node": "start", "port": "append"}]
        }))
        .unwrap();
        manifest_v1.descriptor.input_schema = serde_json::from_value(serde_json::json!({
            "inputs": {
                "start": {
                    "messages": {
                        "type": mf_runtime::ValueType::List(Box::new(mf_runtime::ValueType::Object)),
                        "required": true
                    }
                }
            },
            "stdin": {}
        }))
        .unwrap();
        manifest_v1.descriptor.description =
            mf_runtime::describe_graph(&mf_runtime::CompiledGraph {
                definition: manifest_v1.definition.clone(),
                execution_order: vec!["start".into()],
                relations: Default::default(),
                children: Default::default(),
            })
            .unwrap();
        manifest_v1.descriptor.description.workflow_id =
            mf_telemetry::identity::WorkflowId::from_definition(&"ui-v1", &[]).unwrap();

        let mut manifest_v2 = manifest_v1.clone();
        manifest_v2.descriptor.description.workflow_id =
            mf_telemetry::identity::WorkflowId::from_definition(&"ui-v2", &[]).unwrap();

        let script = format!(
            "{}\nwhile not Path({gate:?}).exists(): time.sleep(0.02)\nemit({{'append':{{'status':'succeeded','messages':[{{'role':'assistant','content':'done'}}],'usages':[]}}}})\nfinish()",
            super::super::tests::HOSTED_RUNNER
        );
        crate::test_support::write_runner(&worker_path, &manifest_v1, &script);
        let launch = ChatLaunch::prepare(
            &worker_path,
            ChatOptions {
                database_path: root.path().join("chat.sqlite"),
                profile: "default".into(),
                run: Default::default(),
            },
        )
        .unwrap();
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();
        view.apply_controller_state(&controller);

        // /reload with extra args is rejected locally without clearing the editor.
        view.editor.insert("/reload extra");
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            &controller,
        );
        assert_eq!(view.notice, "/reload does not take arguments");
        assert_eq!(view.editor.text, "/reload extra");
        assert!(!controller.busy());

        // Idle /reload via Alt+Enter reloads the executable, clears old observation/inspect mode,
        // and preserves the current session.
        let session = controller
            .test_db()
            .create_session("default", None, Some("Keep me".into()))
            .unwrap();
        view.switch(Some(session.clone()));
        view.mode = Mode::Inspect;
        crate::test_support::write_runner(&worker_path, &manifest_v2, &script);
        view.event(
            ChatEvent::Reloaded {
                description: Box::new(manifest_v2.descriptor.description.clone()),
                supports_steering: false,
                supports_model_selection: false,
                model: None,
                context_window: None,
                loading_default_model: false,
                workflow_name: String::new(),
                warning: Some("read-only".into()),
            },
            &controller,
        );
        assert_eq!(view.mode, Mode::Input);
        assert_eq!(
            view.notice,
            "Reloaded workflow (preferences not saved: read-only)"
        );
        view.mode = Mode::Models;
        view.event(
            ChatEvent::Reloaded {
                description: Box::new(manifest_v2.descriptor.description.clone()),
                supports_steering: false,
                supports_model_selection: false,
                model: None,
                context_window: None,
                loading_default_model: false,
                workflow_name: "worker".into(),
                warning: None,
            },
            &controller,
        );
        assert_eq!(view.mode, Mode::Input);
        view.editor.insert("/reload");
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            &controller,
        );
        assert!(view.editor.text.is_empty());
        assert_eq!(view.notice, "Reloading workflow...");
        pump(&mut view, &controller, |v| v.notice == "Reloaded worker");
        assert_eq!(view.mode, Mode::Input);
        assert_eq!(view.notice, "Reloaded worker");
        assert_eq!(
            view.session.as_ref().map(|s| s.id.as_str()),
            Some(session.id.as_str())
        );

        // While retained reply exists, Action::Reload is refused cleanly.
        view.retained = true;
        assert!(!view.act(Action::Reload, &controller));
        assert_eq!(
            view.notice,
            "Save or discard the retained reply before reloading"
        );
        view.retained = false;

        // Start a running turn, queue /reload via editor, verify pending strip & Alt+Up withdraw,
        // then re-queue via Ctrl+P Action::Reload and release the turn.
        view.editor.insert("running turn");
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            &controller,
        );
        pump(&mut view, &controller, |v| v.running);
        assert!(
            view.actions()
                .iter()
                .any(|(action, label)| *action == Action::Reload && label.contains("Queue"))
        );

        view.editor.insert("/reload");
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            &controller,
        );
        assert!(view.editor.text.is_empty());
        assert_eq!(view.notice, "Queued workflow reload");
        let pending = view.pending_inputs(&controller);
        let screen = render_with_pending(&view, 80, 24, &pending);
        assert!(screen.contains("Follow-up: /reload"), "{screen}");

        // Alt+Up withdraws queued /reload back into the editor.
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT), &controller);
        assert_eq!(view.editor.text, "/reload");

        // Re-queue via Action::Reload, release gate, and observe Reloaded after Finished.
        view.editor = Editor::default();
        assert!(!view.act(Action::Reload, &controller));
        assert_eq!(view.notice, "Queued workflow reload");
        std::fs::write(&gate, "").unwrap();
        pump(&mut view, &controller, |v| {
            !v.running && v.notice == "Reloaded worker"
        });
        assert!(view.observation.is_none());

        // Reloading while a running turn is cancelled surfaces the error cleanly.
        let cancelled_root = tempfile::tempdir().unwrap();
        let cancelled_controller =
            ChatController::open(super::super::tests::launch(cancelled_root.path())).unwrap();
        cancelled_controller
            .send(ChatCommand::Submit {
                session_id: None,
                prompt: "cancelled".into(),
            })
            .unwrap();
        loop {
            if matches!(
                super::super::tests::next(&cancelled_controller),
                ChatEvent::Submitted { .. }
            ) {
                break;
            }
        }
        cancelled_controller.cancel();
        assert!(!view.trigger_reload(&cancelled_controller));
        assert!(!view.notice.is_empty());
        cancelled_controller.close().unwrap();

        controller.close().unwrap();
    }

    #[test]
    fn batched_chat_terminal_events_process_debounced_scroll_paste_resize_and_quit() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();
        view.apply_controller_state(&controller);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

        let mut batcher = crate::input::InputBatcher::default();
        let base = Instant::now();
        let mut events = Vec::new();
        for _ in 0..50 {
            batcher.accept(
                Event::Mouse(mouse_event(MouseEventKind::Moved, 5, 5)),
                base,
                &mut events,
            );
            batcher.accept(
                Event::Mouse(mouse_event(MouseEventKind::ScrollUp, 5, 5)),
                base,
                &mut events,
            );
        }
        batcher.accept(Event::Resize(70, 20), base, &mut events);
        batcher.accept(Event::Paste("line1\r\nline2".into()), base, &mut events);
        assert!(
            !view
                .handle_terminal_events(&mut events, &mut terminal, &controller)
                .unwrap()
        );
        assert_eq!(terminal.current_buffer_mut().area, Rect::new(0, 0, 70, 20));
        assert_eq!(view.editor.text, "line1\nline2");

        // Mouse click on Quit in Commands popup exits via handle_terminal_events too.
        view.mode = Mode::Commands;
        let _ = render(&view, 70, 20);
        let popup = view.mouse_layout.get().popup.expect("commands popup");
        let quit_index = view
            .actions()
            .iter()
            .position(|(action, _)| *action == Action::Quit)
            .expect("quit action");
        let mut click_quit = vec![Event::Mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            popup.list.x,
            popup.list.y + quit_index as u16,
        ))];
        assert!(
            view.handle_terminal_events(&mut click_quit, &mut terminal, &controller)
                .unwrap()
        );

        let mut quit_events = vec![Event::Key(KeyEvent::new(
            KeyCode::Char('q'),
            KeyModifiers::CONTROL,
        ))];
        assert!(
            view.handle_terminal_events(&mut quit_events, &mut terminal, &controller)
                .unwrap()
        );
        controller.close().unwrap();
    }

    #[test]
    fn remote_badge_updates_and_renders_all_connection_states() {
        let description = crate::test_support::sample_manifest()
            .descriptor
            .description;
        let mut view = ChatView::new(&description).unwrap();
        let server = mf_protocol::ServerInfo {
            protocol_version: mf_protocol::PROTOCOL_VERSION,
            mode: mf_protocol::ServerMode::Chat,
            workflow_name: "demo".into(),
            workflow_id: "wf-demo".into(),
            description: serde_json::to_value(&description).unwrap(),
            workflow: None,
            chat: Some(mf_protocol::chat::ChatServerInfo {
                profile: "default".into(),
                supports_steering: true,
                supports_tool_confirmation: false,
                supports_model_selection: true,
                active_model: Some("gpt-test".into()),
                active_context_window: Some(64_000),
                loading_default_model: false,
            }),
            flows: None,
        };
        let config = crate::remote::RemoteConfig {
            endpoint: crate::remote::RemoteEndpoint::parse("http://127.0.0.1:1").unwrap(),
            token: None,
            observe: false,
        };
        let controller = ChatController::connect(
            config,
            &server,
            crate::remote::AttachMode::RemoteAttach,
            None,
        )
        .unwrap();
        view.apply_controller_state(&controller);
        assert!(view.remote_badge.is_some());

        for (state, needle) in [
            (
                crate::remote::ConnectionState::Connecting,
                "◌ 127.0.0.1:1 connecting...",
            ),
            (crate::remote::ConnectionState::Connected, "● 127.0.0.1:1"),
            (
                crate::remote::ConnectionState::Reconnecting {
                    attempt: 3,
                    detail: "eof".into(),
                },
                "◌ 127.0.0.1:1 reconnecting #3...",
            ),
            (
                crate::remote::ConnectionState::Disconnected {
                    detail: "closed".into(),
                },
                "✕ 127.0.0.1:1 disconnected",
            ),
        ] {
            view.event(ChatEvent::Connection(state), &controller);
            let screen = render(&view, 120, 24);
            assert!(screen.contains(needle), "missing `{needle}` in:\n{screen}");
        }

        // Committed Finished against a remote controller takes the display_reply == None branch.
        let inv = Invocation::new("s-remote");
        view.latest_invocation = Some(inv.clone());
        view.event(
            ChatEvent::Finished {
                invocation: inv.clone(),
                resolution: Ok(ReconciledCompletion {
                    state: CompletionState::Committed(mf_chat::Completion {
                        invocation: inv,
                        result: mf_chat::ConversationResult::assistant("done"),
                    }),
                    diagnostics: Vec::new(),
                }),
                status: None,
                stderr: String::new(),
                capture_error: None,
            },
            &controller,
        );
        assert!(view.reply.is_some());

        controller.close().unwrap();
    }

    #[test]
    fn remote_finished_handles_stale_invocations_replace_context_phases_and_diagnostics() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();

        let active_inv = Invocation::new("s1");
        let stale_inv = Invocation::new("s1");
        view.latest_invocation = Some(active_inv.clone());
        view.notice = "keep-me".into();

        // Stale invocation is ignored without changing view state.
        view.event(
            ChatEvent::RemoteFinished {
                invocation: stale_inv,
                phase: mf_protocol::chat::SessionPhase::Failed,
                detail: Some("stale".into()),
                notice: None,
                diagnostics: Vec::new(),
                result: None,
                saved: false,
                retained: false,
                stderr: String::new(),
                capture_error: None,
            },
            &controller,
        );
        assert_eq!(view.notice, "keep-me");

        // ReplaceContext result resets context_tokens when saved & succeeded.
        view.context_tokens = Some(1234);
        let replace_result = tool_result(true, false);
        view.event(
            ChatEvent::RemoteFinished {
                invocation: active_inv.clone(),
                phase: mf_protocol::chat::SessionPhase::Succeeded,
                detail: Some("detail fallback".into()),
                notice: None,
                diagnostics: Vec::new(),
                result: Some(replace_result),
                saved: true,
                retained: false,
                stderr: "stderr output".into(),
                capture_error: Some("capture problem".into()),
            },
            &controller,
        );
        assert_eq!(view.context_tokens, None);
        assert!(view.outcome.contains("detail fallback"));
        assert!(view.outcome.contains("capture problem"));
        assert!(view.outcome.contains("stderr output"));

        // Unsaved result with no custom notice uses the default unsaved notice.
        view.event(
            ChatEvent::RemoteFinished {
                invocation: active_inv.clone(),
                phase: mf_protocol::chat::SessionPhase::Unsaved,
                detail: None,
                notice: None,
                diagnostics: Vec::new(),
                result: Some(mf_chat::ConversationResult::assistant("unsaved reply")),
                saved: false,
                retained: true,
                stderr: String::new(),
                capture_error: None,
            },
            &controller,
        );
        assert_eq!(
            view.notice,
            "Result not saved. Ctrl+P to save or discard it"
        );
        assert!(view.retained);

        // No result: check fallback notices across Succeeded, Unsaved, Cancelled, Stopping, Failed.
        for (phase, expected_notice) in [
            (mf_protocol::chat::SessionPhase::Succeeded, "Saved"),
            (
                mf_protocol::chat::SessionPhase::Unsaved,
                "Result not saved. Ctrl+P to save or discard it",
            ),
            (
                mf_protocol::chat::SessionPhase::Cancelled,
                "Turn cancelled. Ctrl+P for recovery",
            ),
            (
                mf_protocol::chat::SessionPhase::Stopping,
                "Turn cancelled. Ctrl+P for recovery",
            ),
            (
                mf_protocol::chat::SessionPhase::Failed,
                "Turn failed. Ctrl+P for recovery",
            ),
        ] {
            view.event(
                ChatEvent::RemoteFinished {
                    invocation: active_inv.clone(),
                    phase,
                    detail: None,
                    notice: None,
                    diagnostics: Vec::new(),
                    result: None,
                    saved: false,
                    retained: false,
                    stderr: String::new(),
                    capture_error: None,
                },
                &controller,
            );
            assert_eq!(view.notice, expected_notice);
        }

        controller.close().unwrap();
    }

    #[test]
    fn run_remote_chat_rejects_invalid_description_and_run_chat_requires_terminal() {
        let bad_server = mf_protocol::ServerInfo {
            protocol_version: mf_protocol::PROTOCOL_VERSION,
            mode: mf_protocol::ServerMode::Chat,
            workflow_name: "broken".into(),
            workflow_id: "wf-broken".into(),
            description: serde_json::json!("not-a-description"),
            workflow: None,
            chat: None,
            flows: None,
        };
        let config = crate::remote::RemoteConfig {
            endpoint: crate::remote::RemoteEndpoint::parse("http://127.0.0.1:1").unwrap(),
            token: None,
            observe: false,
        };
        let err = run_remote_chat(
            config,
            bad_server,
            crate::remote::AttachMode::RemoteAttach,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, ChatRunError::Remote { .. }));

        if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
            let root = tempfile::tempdir().unwrap();
            let launch = super::super::tests::launch(root.path());
            let err = run_chat(&launch.executable, launch.options).unwrap_err();
            assert!(matches!(err, ChatRunError::TerminalRequired));
        }
    }

    #[test]
    fn multi_flow_chat_view_supports_slash_flows_ctrl_f_and_command_palette() {
        assert!(matches!(
            parse_slash_command("/flows"),
            Some(SlashCommand::Flows)
        ));
        assert!(matches!(
            parse_slash_command("/flows extra"),
            Some(SlashCommand::Invalid(_))
        ));

        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let description = launch.runner.description().clone();
        let controller = ChatController::open(launch).unwrap();
        let mut view = ChatView::new(&description).unwrap();
        view.apply_controller_state(&controller);
        assert!(!view.can_switch_flow);
        assert!(
            !view
                .actions()
                .iter()
                .any(|(action, _)| *action == Action::SwitchFlow)
        );

        // Single-flow rejects /flows cleanly.
        view.editor.insert("/flows");
        view.submit(&controller);
        assert!(!view.switch_flow_requested);
        assert!(view.notice.contains("multi-flow"));

        // Multi-flow enables SwitchFlow via /flows, Ctrl+F, and Action::SwitchFlow.
        view.can_switch_flow = true;
        assert!(
            view.actions()
                .iter()
                .any(|(action, _)| *action == Action::SwitchFlow)
        );
        view.editor = Editor::default();
        view.editor.insert("/flows");
        view.submit(&controller);
        assert!(view.switch_flow_requested);

        view.switch_flow_requested = false;
        assert!(view.key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
            &controller,
        ));
        assert!(view.switch_flow_requested);

        view.switch_flow_requested = false;
        assert!(view.act(Action::SwitchFlow, &controller));
        assert!(view.switch_flow_requested);

        // Render hints when can_switch_flow is true without model selection.
        view.supports_model_selection = false;
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
        terminal
            .draw(|frame| view.render(frame, &PendingInputs::default()))
            .unwrap();
        let buf = terminal.backend().buffer();
        let rendered: String = (0..24)
            .map(|y| (0..100).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Ctrl+F flows"), "{rendered}");

        // run_remote_chat_flow rejects invalid workflow description.
        let bad_flow = mf_protocol::flows::FlowInfo {
            name: "broken".into(),
            kind: mf_protocol::flows::FlowKind::Chat,
            executable: "/tmp/broken".into(),
            definition: None,
            workflow_id: "wf-broken".into(),
            description: serde_json::json!("not-a-description"),
            workflow: None,
            chat: None,
            registered_at_ms: 1,
        };
        let err = run_remote_chat_flow(
            crate::remote::RemoteConfig {
                endpoint: crate::remote::RemoteEndpoint::parse("http://127.0.0.1:1").unwrap(),
                token: None,
                observe: false,
            },
            &bad_flow,
            crate::remote::AttachMode::RemoteAttach,
            None,
        )
        .unwrap_err();
        assert!(matches!(err, ChatRunError::Remote { .. }));

        controller.close().unwrap();
    }

    #[test]
    fn up_and_down_recall_prompt_history_preserve_drafts_and_navigate_multiline() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        std::fs::write(
            launch.runner.executable().with_extension("script"),
            format!(
                "{}\nemit({{'append':{{'status':'succeeded','messages':[{{'role':'assistant','content':'ok'}}],'usages':[]}}}})\nfinish()\n",
                super::super::tests::HOSTED_RUNNER
            ),
        )
        .unwrap();
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();

        // Empty history: Up/Down are no-ops and do not bump revision.
        let initial_rev = view.editor.revision;
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        assert!(view.editor.text.is_empty());
        assert_eq!(view.editor.revision, initial_rev);

        // Idle hint advertises Up/Down history.
        assert!(render(&view, 90, 24).contains("Up/Down history"));

        // Submit prompts including consecutive duplicates and a multiline prompt.
        let submit_and_finish = |view: &mut ChatView, text: &str| {
            view.editor.insert(text);
            view.key(
                KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
                &controller,
            );
            pump(view, &controller, |v| {
                !v.running && v.pending.is_none() && v.active.is_none()
            });
        };
        submit_and_finish(&mut view, "first prompt");
        submit_and_finish(&mut view, "line1\nline2\nline3");
        submit_and_finish(&mut view, "third prompt");
        submit_and_finish(&mut view, "third prompt");

        // Alt+Up when idle does not trigger plain history recall.
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT), &controller);
        assert!(view.editor.text.is_empty());

        // Step backward through history: consecutive duplicates collapse, multiline entry does not trap Up.
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "third prompt");
        assert_eq!(view.editor.cursor, "third prompt".len());
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "line1\nline2\nline3");
        assert_eq!(view.editor.cursor, "line1\nline2\nline3".len());
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "first prompt");
        // Pressing Up at oldest entry stays there.
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "first prompt");

        // Step forward back to empty draft.
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.editor.text, "line1\nline2\nline3");
        // Moving cursor inside a recalled multiline entry allows line-by-line Up/Down navigation.
        view.key(
            KeyEvent::new(KeyCode::Left, KeyModifiers::NONE),
            &controller,
        );
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.cursor, "line1\nline".len());
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.cursor, "line".len());
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.editor.cursor, "line1\nline".len());
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.cursor, "line".len());
        // Pressing Up on the first line continues to older history.
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "first prompt");
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.editor.text, "line1\nline2\nline3");
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.editor.text, "third prompt");
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        assert!(view.editor.text.is_empty());

        // Mid-codepoint cursor passed to set_text clamps safely to a UTF-8 char boundary.
        view.editor.set_text("A🦀".into(), 2);
        assert_eq!(view.editor.cursor, 1);
        view.editor.clear();

        // Preserve non-empty multiline UTF-8 draft and cursor across history recall.
        view.editor.insert("A🦀\nB");
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "A🦀\nB");
        assert_eq!(view.editor.cursor, 1);
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "third prompt");
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.editor.text, "A🦀\nB");
        assert_eq!(view.editor.cursor, 1);
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.editor.cursor, "A🦀\nB".len());

        // Editing a recalled prompt exits history navigation and keeps the edited draft.
        view.key(
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            &controller,
        );
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "third prompt");
        view.key(
            KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.editor.text, "third prompt!");
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.editor.text, "third prompt!");
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "third prompt");
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.editor.text, "third prompt!");

        // New chat falls back to recent prompts submitted in this TUI run.
        choose(&mut view, &controller, Action::New);
        assert!(view.editor.text.is_empty());
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "third prompt");
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        assert!(view.editor.text.is_empty());

        // Blank prompts are ignored and prompt history buffers stay bounded by MAX_PROMPT_HISTORY.
        view.record_recent_prompt("   ");
        view.record_turn_prompt("blank-turn", "   ".into());
        for i in 0..=MAX_PROMPT_HISTORY {
            view.record_recent_prompt(&format!("recent-{i}"));
            view.record_turn_prompt(&format!("turn-{i}"), format!("prompt-{i}"));
        }
        assert_eq!(view.recent_prompts.len(), MAX_PROMPT_HISTORY);
        assert_eq!(view.session_prompts.len(), MAX_PROMPT_HISTORY);

        controller.close().unwrap();
    }

    #[test]
    fn up_key_recalls_persisted_session_prompts_and_inflight_queued_or_steered_inputs() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let gate = root.path().join("release");
        std::fs::write(
            launch.runner.executable().with_extension("script"),
            format!(
                "{}\nwhile not Path({gate:?}).exists(): time.sleep(0.02)\nemit({{'append':{{'status':'succeeded','messages':[{{'role':'assistant','content':'done'}}],'usages':[]}}}})\nfinish()\n",
                super::super::tests::HOSTED_RUNNER
            ),
        )
        .unwrap();
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();

        // Populate a persisted session directly in SQLite and switch to it.
        let db = controller.test_db();
        let saved = db
            .create_session("default", None, Some("Saved".into()))
            .unwrap();
        for prompt in ["saved one", "saved two"] {
            let started = db
                .begin_turn(
                    &saved.id,
                    prompt,
                    mf_chat::ModelIdentity {
                        profile: "default".into(),
                        model: None,
                    },
                    None,
                )
                .unwrap();
            db.complete_turn(
                started.invocation,
                mf_chat::ConversationResult::assistant(format!("reply to {prompt}")),
            )
            .unwrap();
        }
        view.switch(Some(saved.clone()));
        view.load_latest(&controller);
        pump(&mut view, &controller, |v| !v.history.pages().is_empty());

        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "saved two");
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "saved one");
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.editor.text, "saved two");
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        assert!(view.editor.text.is_empty());

        // Start a running turn, queue a follow-up and a /reload, and verify plain Up vs Alt+Up.
        view.editor.insert("live turn");
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            &controller,
        );
        pump(&mut view, &controller, |v| v.running && v.active.is_some());

        view.editor.insert("queued follow-up");
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            &controller,
        );
        assert!(view.editor.text.is_empty());

        // Queue /reload as well; it must not pollute prompt history.
        view.editor.insert("/reload");
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            &controller,
        );
        assert!(view.editor.text.is_empty());

        // Plain Up recalls queued prompt -> active live turn -> persisted history.
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "queued follow-up");
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "live turn");
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "saved two");
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.editor.text, "live turn");
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.editor.text, "queued follow-up");
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        assert!(view.editor.text.is_empty());

        // Alt+Up still withdraws from the next-turn queue instead of recalling history.
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT), &controller);
        assert_eq!(view.editor.text, "/reload");

        // Reloading history mid-turn keeps steered prompts without duplicating the running turn's
        // initial prompt, and skips turns already settled in history pages.
        view.editor.clear();
        let active_turn_id = view.active.as_ref().unwrap().invocation.turn_id.clone();
        view.record_turn_prompt(&active_turn_id, "steered update".into());
        let mid_page = db.display_range(&saved.id, 0..10).unwrap();
        view.history.insert(mid_page);
        let settled_turn_id = view.history.pages()[0].messages[0].turn_id.clone();
        view.record_turn_prompt(&settled_turn_id, "already settled".into());

        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "queued follow-up");
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "steered update");
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "live turn");
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "saved two");
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "saved one");
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.editor.text, "saved one");

        controller.cancel();
        pump(&mut view, &controller, |v| {
            !v.running && v.pending.is_none()
        });
        controller.close().unwrap();
    }

    #[test]
    fn schedules_modal_supports_slash_command_events_navigation_and_rendering() {
        use mf_protocol::schedules::{ScheduleInfo, ScheduleState, ScheduleTarget};

        assert!(matches!(
            parse_slash_command("/schedules"),
            Some(SlashCommand::Schedules)
        ));
        assert!(matches!(
            parse_slash_command("/schedules extra"),
            Some(SlashCommand::Invalid(_))
        ));

        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let db = ChatDatabase::open(&launch.options.database_path).unwrap();
        let saved_session = db
            .create_session(&launch.options.profile, Some("Scheduled chat".into()), None)
            .unwrap();
        drop(db);
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();

        // Without a remote badge, /schedules reports a clear notice.
        view.editor.insert("/schedules");
        view.submit(&controller);
        assert!(view.notice.contains("only available when attached"));
        assert_eq!(view.mode, Mode::Input);

        // Enable remote attach state and verify palette action + /schedules opens Mode::Schedules.
        view.remote_badge = Some((
            "127.0.0.1:8787".into(),
            crate::remote::ConnectionState::Connected,
        ));
        assert!(
            view.actions()
                .iter()
                .any(|(action, _)| *action == Action::Schedules)
        );
        view.editor.clear();
        view.editor.insert("/schedules");
        view.submit(&controller);
        assert_eq!(view.mode, Mode::Schedules);

        let sched = ScheduleInfo {
            id: "sched-chat-1".into(),
            name: Some("Daily summary".into()),
            flow: "assistant".into(),
            expr: "@daily 09:00".into(),
            timezone: Some("UTC".into()),
            enabled: true,
            state: ScheduleState::Active,
            target: ScheduleTarget::Chat {
                prompt: "Summarize updates".into(),
                session_id: None,
                queue_if_busy: true,
            },
            created_at_ms: 100,
            updated_at_ms: 100,
            next_window_start_ms: Some(1_900_000_000_000),
            next_window_end_ms: Some(1_900_000_000_000),
            planned_fire_at_ms: Some(1_900_000_000_000),
            last_fire_at_ms: None,
            last_run_id: None,
            last_session_id: None,
            last_turn_id: None,
            last_status: None,
            last_error: None,
            run_count: 0,
        };
        view.event(ChatEvent::Schedules(Ok(vec![sched.clone()])), &controller);
        assert_eq!(view.schedules.len(), 1);

        let screen = render(&view, 110, 32);
        assert!(screen.contains("Schedules (1)"), "{screen}");
        assert!(screen.contains("Daily summary"), "{screen}");

        // Enter without a session reports notice and stays in modal.
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.mode, Mode::Schedules);
        assert!(
            view.schedules_notice
                .as_deref()
                .unwrap()
                .contains("has not created a session")
        );

        // Two-step delete sets confirmation on first press and cancels on Esc.
        view.key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(
            view.confirm_delete_schedule.as_deref(),
            Some("sched-chat-1")
        );
        // Second 'd' sends DeleteSchedule (local controller emits ScheduleNotice).
        view.key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &controller,
        );
        assert!(view.confirm_delete_schedule.is_none());
        pump(&mut view, &controller, |v| {
            v.schedules_notice
                .as_deref()
                .is_some_and(|n| n.contains("running server"))
        });

        // Exercise Up/Down, refresh ('g'), pause ('p'), mouse click, and unknown key in Mode::Schedules.
        let mut sched_with_session = sched.clone();
        sched_with_session.id = "sched-chat-2".into();
        sched_with_session.created_at_ms = 50;
        sched_with_session.last_session_id = Some(saved_session.id.clone());
        view.event(
            ChatEvent::Schedules(Ok(vec![sched.clone(), sched_with_session])),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.selected, 1);
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        assert_eq!(view.selected, 0);
        view.key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE),
            &controller,
        );
        // Render Mode::Schedules and verify viewport drag selection + right-click/y/Ctrl+Y/Ctrl+C/Esc.
        let (sched_clip, sched_copied) = RecordingClipboard::new();
        view.clipboard = Box::new(sched_clip);
        let sched_screen = render(&view, 100, 28);
        let sched_row = sched_screen
            .lines()
            .position(|line| line.contains("Schedules"))
            .unwrap() as u16;
        for ev in [
            mouse_event(MouseEventKind::Down(MouseButton::Left), 0, sched_row),
            mouse_event(MouseEventKind::Drag(MouseButton::Left), 40, sched_row),
            mouse_event(MouseEventKind::Up(MouseButton::Left), 40, sched_row),
            mouse_event(MouseEventKind::Down(MouseButton::Right), 20, sched_row),
        ] {
            assert!(!view.mouse(ev, &controller));
        }
        assert_eq!(sched_copied.lock().unwrap().len(), 1);
        assert!(
            view.schedules_notice
                .as_deref()
                .is_some_and(|n| n.starts_with("Copied selection (")),
            "{:?}",
            view.schedules_notice
        );
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            &controller,
        );
        assert_eq!(sched_copied.lock().unwrap().len(), 2);
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(sched_copied.lock().unwrap().len(), 3);
        view.key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &controller,
        );
        assert_eq!(sched_copied.lock().unwrap().len(), 4);
        // First Esc clears Schedules selection while keeping Mode::Schedules open.
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        assert!(!view.schedules_selection.borrow().has_selection());
        assert_eq!(view.mode, Mode::Schedules);

        // Enter on schedule with last_session_id closes modal and triggers Load.
        view.selected = 1;
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.mode, Mode::Input);

        // Action::Schedules opens Mode::Schedules; Schedules(Err) & Schedules(Ok(empty)) update state.
        assert!(!view.act(Action::Schedules, &controller));
        assert_eq!(view.mode, Mode::Schedules);
        view.event(ChatEvent::Schedules(Err("boom".into())), &controller);
        assert!(view.schedules_notice.as_deref().unwrap().contains("boom"));
        view.event(ChatEvent::Schedules(Ok(Vec::new())), &controller);
        assert_eq!(view.selected, 0);

        // Live schedule upsert & delete events update the local schedule list while in Mode::Schedules.
        let mut paused = sched;
        paused.enabled = false;
        paused.state = ScheduleState::Paused;
        view.event(
            ChatEvent::ScheduleUpserted {
                schedule: Box::new(paused),
                notice: Some("Paused".into()),
            },
            &controller,
        );
        assert_eq!(view.schedules[0].state, ScheduleState::Paused);
        view.confirm_delete_schedule = Some("sched-chat-1".into());
        view.event(
            ChatEvent::ScheduleDeleted {
                id: "sched-chat-1".into(),
                notice: Some("Deleted".into()),
            },
            &controller,
        );
        assert!(view.schedules.is_empty());
        assert!(view.confirm_delete_schedule.is_none());

        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        assert_eq!(view.mode, Mode::Input);

        controller.close().unwrap();
    }

    #[test]
    fn tool_confirmation_bar_renders_above_prompt_and_handles_keys() {
        let dir = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(dir.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();

        // Calling respond_tool_confirmation when no confirmations are pending is a no-op.
        view.respond_tool_confirmation(true, &controller);

        let long_command = "echo ".to_owned() + &"a".repeat(200);
        let req = mf_protocol::chat::ToolConfirmationDto {
            id: "t1:c1:confirm-1".into(),
            invocation: mf_protocol::chat::InvocationInfo {
                session_id: "s-1".into(),
                turn_id: "t-1".into(),
                call_id: "c-1".into(),
            },
            tool_call_id: "call_bash_1".into(),
            tool_name: "bash".into(),
            arguments: serde_json::json!({"command": long_command}),
            decision: "ask_user".into(),
            risk_level: "medium".into(),
            user_authorization: "implied".into(),
            rationale: "Modifies local git HEAD; please confirm.".into(),
        };
        let req2 = mf_protocol::chat::ToolConfirmationDto {
            id: "t1:c1:confirm-2".into(),
            decision: "deny".into(),
            risk_level: "high".into(),
            arguments: serde_json::json!({"command": "git reset --hard"}),
            ..req.clone()
        };
        let req3 = mf_protocol::chat::ToolConfirmationDto {
            id: "t1:c1:confirm-3".into(),
            decision: "review_error".into(),
            risk_level: "high".into(),
            arguments: serde_json::json!({"command": "echo ok"}),
            rationale: "Auto-review service error (fail-closed): HTTP 500".into(),
            ..req.clone()
        };
        let (err_title, err_color, _) = tool_confirmation_bar_content(&req3, 1);
        assert!(err_title.contains("[REVIEWER ERROR]"), "{err_title}");
        assert_eq!(err_color, Color::Red);
        view.event(
            ChatEvent::ToolConfirmations(vec![req, req2, req3]),
            &controller,
        );
        assert_eq!(view.pending_confirmations.len(), 3);
        assert!(view.notice.contains("Confirmation required for `bash`"));

        // Very small viewport skips confirmation bar cleanly and blocks blind 'y' approval.
        let tiny = render(&view, 18, 6);
        assert!(!tiny.contains("Tool confirmation"), "{tiny}");
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.pending_confirmations.len(), 3);
        assert!(view.notice.contains("not visible"), "{}", view.notice);

        // Normal viewport docks confirmation bar above prompt with verdict, queue counter, truncation, and key hints.
        let screen = render(&view, 100, 28);
        assert!(screen.contains("Tool confirmation (1/3)"), "{screen}");
        assert!(screen.contains("bash"), "{screen}");
        assert!(screen.contains("ask_user"), "{screen}");
        assert!(screen.contains("medium"), "{screen}");
        assert!(screen.contains("Modifies local git HEAD"), "{screen}");
        assert!(screen.contains("chars)"), "{screen}");
        assert!(
            screen.contains("[y] Approve | [n / Esc] Deny | PgUp/PgDn scroll"),
            "{screen}"
        );

        // Plain Enter in Input mode must NOT approve a risky tool confirmation.
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.pending_confirmations.len(), 3);

        // Ctrl+P opens Commands palette; Esc closes it without approving/denying pending confirmations.
        view.key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            &controller,
        );
        assert_eq!(view.mode, Mode::Commands);
        let cmd_screen = render(&view, 100, 28);
        assert!(cmd_screen.contains("Commands"), "{cmd_screen}");
        assert!(
            !cmd_screen.contains("[y] Approve | [n / Esc] Deny"),
            "{cmd_screen}"
        );
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        assert_eq!(view.mode, Mode::Input);
        assert_eq!(view.pending_confirmations.len(), 3);

        // Mouse scrolling on transcript and PageUp/PageDown work while confirmation bar is open; clicks do not leak.
        assert!(!view.mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 5,
                row: 3,
                modifiers: KeyModifiers::NONE,
            },
            &controller,
        ));
        assert!(!view.mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 5,
                row: 3,
                modifiers: KeyModifiers::NONE,
            },
            &controller,
        ));
        assert!(!view.mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 5,
                row: 3,
                modifiers: KeyModifiers::NONE,
            },
            &controller,
        ));
        view.key(
            KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
            &controller,
        );

        // Pressing an unrelated key while confirmation bar is open does not dismiss it or leak to editor.
        view.key(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.pending_confirmations.len(), 3);
        assert!(view.editor.text.is_empty());

        // Pressing 'n' attempts to respond to the controller (reports error cleanly when no turn is active).
        view.key(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
            &controller,
        );
        assert!(view.notice.contains("no pending tool confirmation"));

        // Wire a live ToolConfirmationInbox on the local controller and resolve items via 'y' and 'n'.
        let inbox = mf_chat::ToolConfirmationInbox::new(mf_chat::Invocation::new("s-1"));
        {
            let super::ChatControllerInner::Local(ref local) = controller.inner else {
                panic!("expected local controller");
            };
            *local.confirmation.lock().unwrap() = Some(inbox.clone());
        }
        let make_args = |decision: &str, risk: &str| {
            mf_runtime::WorkflowArguments::try_from(serde_json::json!({
                "params.tool_call_id": "call_bash_1",
                "params.tool_name": "bash",
                "params.arguments": {"command": "echo ok"},
                "params.decision": decision,
                "params.risk_level": risk,
                "params.user_authorization": "explicit",
                "params.rationale": "Check."
            }))
            .unwrap()
        };
        let cb1 = inbox.callback();
        let args1 = make_args("deny", "high");
        let h1 = std::thread::spawn(move || {
            cb1.call(&args1, &mf_runtime::StreamCancellation::default())
                .unwrap()
                .delivered()
        });
        while inbox.pending().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let cb2 = inbox.callback();
        let args2 = make_args("approve", "low");
        let h2 = std::thread::spawn(move || {
            cb2.call(&args2, &mf_runtime::StreamCancellation::default())
                .unwrap()
                .delivered()
        });
        while inbox.pending().len() < 2 {
            std::thread::sleep(Duration::from_millis(5));
        }

        let live_dtos: Vec<mf_protocol::chat::ToolConfirmationDto> = inbox
            .pending()
            .into_iter()
            .map(|r| mf_protocol::chat::ToolConfirmationDto {
                id: r.id,
                invocation: mf_protocol::chat::InvocationInfo {
                    session_id: r.invocation.session_id,
                    turn_id: r.invocation.turn_id,
                    call_id: r.invocation.call_id,
                },
                tool_call_id: r.tool_call_id,
                tool_name: r.tool_name,
                arguments: r.arguments,
                decision: r.decision,
                risk_level: r.risk_level,
                user_authorization: r.user_authorization,
                rationale: r.rationale,
            })
            .collect();
        view.event(ChatEvent::ToolConfirmations(live_dtos), &controller);

        // Ctrl+P then Enter executes the command palette action and NEVER approves the live inbox.
        view.key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            &controller,
        );
        assert_eq!(view.mode, Mode::Commands);
        let switch_idx = view
            .actions()
            .iter()
            .position(|(action, _)| *action == Action::Switch)
            .expect("Switch action in palette");
        view.selected = switch_idx;
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.mode, Mode::Sessions);
        assert_eq!(inbox.pending().len(), 2);
        assert_eq!(view.pending_confirmations.len(), 2);
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        assert_eq!(view.mode, Mode::Input);

        // Before rendering the new live confirmation (or when hidden in a tiny viewport), 'y' must NOT approve it.
        let tiny_live = render(&view, 18, 6);
        assert!(!tiny_live.contains("Tool confirmation"), "{tiny_live}");
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(inbox.pending().len(), 2);
        assert!(view.notice.contains("not visible"), "{}", view.notice);

        // First item shows [OVERRIDE DENY] banner and is approved via explicit 'y' (not Enter).
        let deny_screen = render(&view, 100, 28);
        assert!(deny_screen.contains("[OVERRIDE DENY]"), "{deny_screen}");
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(inbox.pending().len(), 2);
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.pending_confirmations.len(), 1);
        assert!(view.notice.contains("Approved tool `bash`"));
        assert_eq!(h1.join().unwrap()["approved"], serde_json::json!(true));

        // Pressing 'y' immediately before the second confirmation is visibly rendered must NOT approve it.
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(inbox.pending().len(), 1);
        assert_eq!(view.pending_confirmations.len(), 1);
        assert!(view.notice.contains("not visible"), "{}", view.notice);

        // Second item renders single-item title + green low/approve styling and is denied via 'n'.
        let screen2 = render(&view, 100, 28);
        assert!(screen2.contains("Tool confirmation "), "{screen2}");
        assert!(screen2.contains("approve"), "{screen2}");
        assert!(screen2.contains("low"), "{screen2}");
        view.key(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
            &controller,
        );
        assert!(view.pending_confirmations.is_empty());
        assert!(view.notice.contains("Denied tool `bash`"));
        assert_eq!(h2.join().unwrap()["approved"], serde_json::json!(false));

        // Clearing pending confirmations removes the docked bar cleanly.
        let cleared = render(&view, 100, 28);
        assert!(!cleared.contains("Tool confirmation"), "{cleared}");

        controller.close().unwrap();
    }

    #[test]
    fn session_list_supports_two_step_delete_confirmation_and_handles_active_and_pagination() {
        let root = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(root.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        let controller = ChatController::open(launch).unwrap();

        // Pressing 'd' on "No saved chats yet" does not arm confirmation.
        view.act(Action::Switch, &controller);
        pump(&mut view, &controller, |v| v.sessions.is_some());
        let empty_screen = render(&view, 80, 24);
        assert!(empty_screen.contains("d delete"));
        view.key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &controller,
        );
        assert!(view.confirm_delete_session.is_none());
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        assert_eq!(view.mode, Mode::Input);

        // Seed 3 sessions and open the first one with a saved turn and draft.
        let db = controller.test_db();
        let first = db
            .create_session("default", None, Some("Alpha chat".into()))
            .unwrap();
        let second = db
            .create_session("default", None, Some("Beta chat".into()))
            .unwrap();
        let third = db
            .create_session("default", None, Some("Gamma chat".into()))
            .unwrap();
        let started = db
            .begin_turn(
                &first.id,
                "hello alpha",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: None,
                },
                None,
            )
            .unwrap();
        db.complete_turn(
            started.invocation,
            mf_chat::ConversationResult::assistant("alpha reply"),
        )
        .unwrap();

        // Keep a draft on the fresh new-chat slot ("") and on `first`.
        view.editor.insert("fresh draft");
        view.switch(Some(first.clone()));
        view.load_latest(&controller);
        pump(&mut view, &controller, |v| !v.history.pages().is_empty());
        view.editor.insert("alpha draft");

        // Open session picker (`Switch chat`).
        view.act(Action::Switch, &controller);
        pump(&mut view, &controller, |v| v.sessions.is_some());
        assert_eq!(view.mode, Mode::Sessions);
        assert_eq!(view.sessions.as_ref().unwrap().sessions.len(), 3);

        // Move to `second` ("Beta chat") and press 'd' -> arms confirmation, renders warning.
        view.selected = view
            .sessions
            .as_ref()
            .unwrap()
            .sessions
            .iter()
            .position(|s| s.id == second.id)
            .unwrap();
        view.key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(
            view.confirm_delete_session.as_deref(),
            Some(second.id.as_str())
        );
        let confirm_screen = render(&view, 80, 24);
        assert!(confirm_screen.contains("Delete \"Beta chat\"?"));
        assert!(confirm_screen.contains("d/y confirm delete"));

        // Pressing Esc cancels confirmation while staying in Mode::Sessions.
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        assert!(view.confirm_delete_session.is_none());
        assert_eq!(view.mode, Mode::Sessions);
        assert!(db.session(&second.id).is_ok());

        // Arm again and cancel with 'n', then arm again and cancel via Down movement.
        view.key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(
            view.confirm_delete_session.as_deref(),
            Some(second.id.as_str())
        );
        view.key(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
            &controller,
        );
        assert!(view.confirm_delete_session.is_none());
        assert_eq!(view.mode, Mode::Sessions);

        view.key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            &controller,
        );
        assert!(view.confirm_delete_session.is_none());
        view.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), &controller);
        view.key(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.mode, Mode::Sessions);

        // Delete `third` using Delete -> 'y'.
        view.selected = view
            .sessions
            .as_ref()
            .unwrap()
            .sessions
            .iter()
            .position(|s| s.id == third.id)
            .unwrap();
        view.key(
            KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(
            view.confirm_delete_session.as_deref(),
            Some(third.id.as_str())
        );
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert!(view.confirm_delete_session.is_none());
        pump(&mut view, &controller, |v| {
            v.sessions
                .as_ref()
                .is_some_and(|p| p.sessions.iter().all(|s| s.id != third.id))
        });
        assert_eq!(view.mode, Mode::Sessions);
        assert!(db.session(&third.id).is_err());
        assert!(view.notice.contains("Deleted chat \"Gamma chat\""));
        assert!(view.selected < view.session_rows().len());

        // Now delete the currently active session (`first`) using 'd' -> 'd'.
        view.selected = view
            .sessions
            .as_ref()
            .unwrap()
            .sessions
            .iter()
            .position(|s| s.id == first.id)
            .unwrap();
        view.key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &controller,
        );
        pump(&mut view, &controller, |v| v.session.is_none());
        assert_eq!(view.mode, Mode::Sessions);
        assert!(db.session(&first.id).is_err());
        assert!(view.history.pages().is_empty());
        assert!(!view.drafts.contains_key(&first.id));
        assert_eq!(view.editor.text, "fresh draft");
        assert!(view.notice.contains("Deleted chat \"Alpha chat\""));

        // Close popup and verify clean welcome state.
        view.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &controller);
        assert_eq!(view.mode, Mode::Input);
        assert!(render(&view, 80, 24).contains("What would you like to work on?"));

        // Verify deleting the last session on a paginated page updates `next_after` safely.
        for index in 0..52 {
            db.create_session("default", None, Some(format!("page-{index}")))
                .unwrap();
        }
        view.act(Action::Switch, &controller);
        pump(&mut view, &controller, |v| v.sessions.is_some());
        let last_on_page = view
            .sessions
            .as_ref()
            .unwrap()
            .sessions
            .last()
            .unwrap()
            .id
            .clone();
        assert_eq!(
            view.sessions.as_ref().unwrap().next_after.as_deref(),
            Some(last_on_page.as_str())
        );
        // Pressing 'd' on "More chats..." does not arm confirmation.
        view.selected = view.sessions.as_ref().unwrap().sessions.len();
        view.key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &controller,
        );
        assert!(view.confirm_delete_session.is_none());

        // Delete the last session on page 1 and confirm "More chats..." still paginates cleanly.
        view.selected = view.sessions.as_ref().unwrap().sessions.len() - 1;
        view.key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &controller,
        );
        view.key(
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
            &controller,
        );
        pump(&mut view, &controller, |v| {
            v.sessions
                .as_ref()
                .is_some_and(|p| p.sessions.iter().all(|s| s.id != last_on_page))
        });
        assert_ne!(
            view.sessions.as_ref().unwrap().next_after.as_deref(),
            Some(last_on_page.as_str())
        );
        view.selected = view.sessions.as_ref().unwrap().sessions.len();
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        pump(&mut view, &controller, |v| v.sessions.is_some());
        assert!(!view.sessions.as_ref().unwrap().sessions.is_empty());

        // Remote deletion event for active session while in Mode::Browse resets to Mode::Input.
        view.switch(Some(second.clone()));
        view.mode = Mode::Browse;
        view.confirm_delete_session = Some(second.id.clone());
        view.pending_initial_session = Some(second.id.clone());
        view.sessions_after = Some(second.id.clone());
        view.event(
            ChatEvent::SessionDeleted {
                id: second.id.clone(),
                notice: None,
            },
            &controller,
        );
        assert!(view.session.is_none());
        assert!(view.confirm_delete_session.is_none());
        assert!(view.pending_initial_session.is_none());
        assert!(view.sessions_after.is_none());
        assert_eq!(view.mode, Mode::Input);
        assert_eq!(view.notice, "Current chat was deleted");

        // Deleting the sole item on a page whose `next_after` matches it triggers a refresh,
        // and a fallback notice is preserved when the deleted ID is not in the current page.
        view.mode = Mode::Sessions;
        view.sessions = Some(SessionPage {
            sessions: vec![second.clone()],
            next_after: Some(second.id.clone()),
        });
        view.event(
            ChatEvent::SessionDeleted {
                id: second.id.clone(),
                notice: Some("Deleted chat".into()),
            },
            &controller,
        );
        assert!(view.sessions.is_none());
        pump(&mut view, &controller, |v| v.sessions.is_some());
        view.event(
            ChatEvent::SessionDeleted {
                id: "already-gone".into(),
                notice: Some("Deleted chat \"Gone\"".into()),
            },
            &controller,
        );
        assert_eq!(view.notice, "Deleted chat \"Gone\"");

        controller.close().unwrap();
    }

    #[test]
    fn subagent_view_handles_tool_confirmation_in_place_and_prefers_latest_run_after_review() {
        let dir = tempfile::tempdir().unwrap();
        let launch = super::super::tests::launch(dir.path());
        let mut view = ChatView::new(launch.runner.description()).unwrap();
        view.show_execution = false;
        let controller = ChatController::open(launch).unwrap();
        let session = controller
            .test_db()
            .create_session("default", None, Some("Reviewed sub-agent".into()))
            .unwrap();
        let started = controller
            .test_db()
            .begin_turn(
                &session.id,
                "Investigate with researcher",
                mf_chat::ModelIdentity {
                    profile: "default".into(),
                    model: Some("chat-model".into()),
                },
                None,
            )
            .unwrap();
        view.switch(Some(session));
        view.latest_invocation = Some(started.invocation.clone());
        view.running = true;

        let mut cap = capture(controller.test_db(), &started.invocation);
        cap.apply(mf_chat::PreviewEvent {
            invocation: started.invocation.clone(),
            delta: mf_chat::PreviewDelta::ToolCall {
                delta: mf_chat::ToolCallDelta {
                    model_call_id: "root-m1".into(),
                    index: 0,
                    arguments: "{\"task\":\"audit\"}".into(),
                    id: Some("call-sub".into()),
                    name: Some("researcher".into()),
                },
            },
        })
        .unwrap();
        let review_frame = mf_chat::AgentCallFrame {
            model_call_id: "root-m1".into(),
            tool_call_id: "call-sub".into(),
            name: "researcher (review)".into(),
        };
        let dispatch_frame = mf_chat::AgentCallFrame {
            model_call_id: "root-m1".into(),
            tool_call_id: "call-sub".into(),
            name: "researcher".into(),
        };
        for env in [
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![review_frame.clone()],
                event: mf_chat::SubAgentEvent::RunStarted {
                    data: mf_chat::SubAgentRunStarted {
                        agent_name: "researcher (review)".into(),
                        model: Some("reviewer-model".into()),
                        started_at: Some(1_000),
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![review_frame.clone()],
                event: mf_chat::SubAgentEvent::RunFinished {
                    data: mf_chat::SubAgentRunFinished {
                        status: "succeeded".into(),
                        error: None,
                        finished_at: Some(1_500),
                        duration_ms: Some(500),
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![dispatch_frame.clone()],
                event: mf_chat::SubAgentEvent::RunStarted {
                    data: mf_chat::SubAgentRunStarted {
                        agent_name: "researcher".into(),
                        model: Some("worker-model".into()),
                        started_at: Some(1_600),
                    },
                },
            },
            mf_chat::SubAgentEventEnvelope {
                call_path: vec![dispatch_frame.clone()],
                event: mf_chat::SubAgentEvent::Text {
                    delta: mf_chat::TextDelta {
                        model_call_id: "sub-m1".into(),
                        text: "Auditing files".into(),
                    },
                },
            },
        ] {
            cap.apply(mf_chat::PreviewEvent {
                invocation: started.invocation.clone(),
                delta: mf_chat::PreviewDelta::SubAgent { delta: env },
            })
            .unwrap();
        }
        view.replace_preview(cap.frame.clone());

        // Main chat attaches the latest (real dispatched) sub-agent run, never Observed tools.
        let main_screen = render(&view, 120, 28);
        assert!(
            main_screen.contains("Sub-agent researcher [Running]"),
            "{main_screen}"
        );
        assert!(main_screen.contains("Auditing files"), "{main_screen}");
        assert!(!main_screen.contains("Observed tools"), "{main_screen}");

        // Open Mode::SubAgent -> opens the active `researcher` run, not the finished review run.
        let root_key = tool_key(&started.invocation.turn_id, "call-sub");
        view.mode = Mode::Browse;
        view.focused_tool = Some(root_key);
        view.key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.mode, Mode::SubAgent);
        assert_eq!(
            view.subagent_stack.last().map(SubAgentFocus::label),
            Some("researcher")
        );

        // Wire two live confirmation requests while viewing Mode::SubAgent to exercise
        // hidden-bar rendering, approve-while-hidden guard, in-place deny, and in-place approve.
        let inbox = mf_chat::ToolConfirmationInbox::new(started.invocation.clone());
        {
            let super::ChatControllerInner::Local(ref local) = controller.inner else {
                panic!("expected local controller");
            };
            *local.confirmation.lock().unwrap() = Some(inbox.clone());
        }
        let cb_deny = inbox.callback();
        let deny_args = mf_runtime::WorkflowArguments::try_from(serde_json::json!({
            "params.tool_call_id": "call-inner-deny",
            "params.tool_name": "bash",
            "params.arguments": {"command": "rm -rf /tmp/example"},
            "params.decision": "ask_user",
            "params.risk_level": "high",
            "params.user_authorization": "none",
            "params.rationale": "Destructive command inside sub-agent."
        }))
        .unwrap();
        let deny_handle = std::thread::spawn(move || {
            cb_deny
                .call(&deny_args, &mf_runtime::StreamCancellation::default())
                .unwrap()
                .delivered()
        });
        while inbox.pending().is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let cb_approve = inbox.callback();
        let approve_args = mf_runtime::WorkflowArguments::try_from(serde_json::json!({
            "params.tool_call_id": "call-inner-bash",
            "params.tool_name": "bash",
            "params.arguments": {"command": "cargo test"},
            "params.decision": "ask_user",
            "params.risk_level": "medium",
            "params.user_authorization": "implied",
            "params.rationale": "Runs test command inside sub-agent."
        }))
        .unwrap();
        let approve_handle = std::thread::spawn(move || {
            cb_approve
                .call(&approve_args, &mf_runtime::StreamCancellation::default())
                .unwrap()
                .delivered()
        });
        while inbox.pending().len() < 2 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let dtos: Vec<mf_protocol::chat::ToolConfirmationDto> = inbox
            .pending()
            .into_iter()
            .map(|r| mf_protocol::chat::ToolConfirmationDto {
                id: r.id,
                invocation: mf_protocol::chat::InvocationInfo {
                    session_id: r.invocation.session_id,
                    turn_id: r.invocation.turn_id,
                    call_id: r.invocation.call_id,
                },
                tool_call_id: r.tool_call_id,
                tool_name: r.tool_name,
                arguments: r.arguments,
                decision: r.decision,
                risk_level: r.risk_level,
                user_authorization: r.user_authorization,
                rationale: r.rationale,
            })
            .collect();
        view.event(ChatEvent::ToolConfirmations(dtos), &controller);

        // When the viewport is too short to display the confirmation bar in Mode::SubAgent,
        // the footer warns the user, 'y' refuses to approve blindly, and 'n' denies in-place.
        let tiny_sub_screen = render(&view, 60, 5);
        assert!(
            tiny_sub_screen.contains("Confirmation hidden (enlarge window)"),
            "{tiny_sub_screen}"
        );
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.pending_confirmations.len(), 2);
        assert!(view.notice.contains("not visible"), "{}", view.notice);

        view.key(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.mode, Mode::SubAgent);
        assert_eq!(view.pending_confirmations.len(), 1);
        let denied = deny_handle.join().unwrap();
        assert_eq!(
            denied.get("approved"),
            Some(&mf_runtime::ValueRef::from(false))
        );

        // Confirmation bar docks inside Mode::SubAgent without kicking the user out.
        let sub_screen = render(&view, 120, 28);
        assert!(
            sub_screen.contains("Sub-agent  /  researcher  ·  Running · worker-model"),
            "{sub_screen}"
        );
        assert!(sub_screen.contains("Tool confirmation"), "{sub_screen}");
        assert!(
            sub_screen.contains("[y] Approve | [n] Deny"),
            "{sub_screen}"
        );

        // Pressing 'y' approves the remaining request in-place while remaining in Mode::SubAgent.
        view.key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &controller,
        );
        assert_eq!(view.mode, Mode::SubAgent);
        assert!(view.pending_confirmations.is_empty());
        let decision = approve_handle.join().unwrap();
        assert_eq!(
            decision.get("approved"),
            Some(&mf_runtime::ValueRef::from(true))
        );

        // Unmatched live sub-agent deduplication and skipping when output or execution already
        // claims the parent tool call id.
        let empty_executions = BTreeMap::new();
        let deduped = live_messages(
            &started.invocation.turn_id,
            &[],
            &empty_executions,
            &cap.frame.subagents,
            &cap.frame.subagent_order,
            &[],
            &view.subagent_cache,
        );
        assert_eq!(deduped.unmatched.len(), 1);
        assert!(
            deduped.unmatched[0].title.contains("researcher")
                && !deduped.unmatched[0].title.contains("(review)"),
            "{}",
            deduped.unmatched[0].title
        );

        let mut output_only_cap = capture(controller.test_db(), &started.invocation);
        output_only_cap
            .apply(mf_chat::PreviewEvent {
                invocation: started.invocation.clone(),
                delta: mf_chat::PreviewDelta::ToolOutput {
                    delta: mf_chat::ToolOutputUpdate {
                        context: mf_chat::ToolOutputContext {
                            model_call_id: "root-m1".into(),
                            tool_call_id: "call-sub".into(),
                            name: "researcher".into(),
                        },
                        value: "streaming output".into(),
                    },
                },
            })
            .unwrap();
        let with_output_only = live_messages(
            &started.invocation.turn_id,
            &output_only_cap.frame.segments,
            &empty_executions,
            &cap.frame.subagents,
            &cap.frame.subagent_order,
            &[],
            &view.subagent_cache,
        );
        assert!(with_output_only.unmatched.is_empty());

        let claimed_by_exec: BTreeMap<String, mf_chat::ToolExecution> = [(
            "call-sub".to_owned(),
            mf_chat::ToolExecution {
                name: "researcher".into(),
                phase: Some(mf_chat::ToolExecutionPhase::Running),
                duration_ns: None,
            },
        )]
        .into_iter()
        .collect();
        let with_exec_only = live_messages(
            &started.invocation.turn_id,
            &[],
            &claimed_by_exec,
            &cap.frame.subagents,
            &cap.frame.subagent_order,
            &[],
            &view.subagent_cache,
        );
        assert_eq!(with_exec_only.unmatched.len(), 1);

        // When a reviewed leaf tool's review run is finished but execution is still Running,
        // the tool header reflects [Running] rather than stale [Succeeded]. When both a
        // persisted sub-agent run and its tool execution succeeded, the persisted badge wins.
        let executions: BTreeMap<String, mf_chat::ToolExecution> = [
            (
                "call-leaf".to_owned(),
                mf_chat::ToolExecution {
                    name: "bash".into(),
                    phase: Some(mf_chat::ToolExecutionPhase::Running),
                    duration_ns: None,
                },
            ),
            (
                "call-persisted".to_owned(),
                mf_chat::ToolExecution {
                    name: "researcher".into(),
                    phase: Some(mf_chat::ToolExecutionPhase::Succeeded),
                    duration_ns: Some(250_000_000),
                },
            ),
        ]
        .into_iter()
        .collect();
        let persisted_runs = vec![mf_chat::AgentRunSummary {
            id: "persisted-run-1".into(),
            turn_id: started.invocation.turn_id.clone(),
            parent_run_id: None,
            parent_model_call_id: "root-m1".into(),
            parent_tool_call_id: "call-persisted".into(),
            agent_name: "researcher".into(),
            model: Some("worker-model".into()),
            depth: 1,
            state: "succeeded".into(),
            started_at: 1_000,
            finished_at: Some(1_200),
            duration_ms: Some(200),
            error: None,
            message_count: 2,
            assistant_rounds: 1,
            tool_call_count: 0,
            child_run_count: 0,
            input_tokens: 10,
            output_tokens: 5,
            total_tokens: 15,
            llm_calls: 1,
        }];
        let leaf_review_frame = mf_chat::AgentCallFrame {
            model_call_id: "root-m1".into(),
            tool_call_id: "call-leaf".into(),
            name: "bash (review)".into(),
        };
        let mut leaf_cap = capture(controller.test_db(), &started.invocation);
        leaf_cap
            .apply(mf_chat::PreviewEvent {
                invocation: started.invocation.clone(),
                delta: mf_chat::PreviewDelta::ToolCall {
                    delta: mf_chat::ToolCallDelta {
                        model_call_id: "root-m1".into(),
                        index: 0,
                        arguments: "{\"command\":\"sleep 1\"}".into(),
                        id: Some("call-leaf".into()),
                        name: Some("bash".into()),
                    },
                },
            })
            .unwrap();
        leaf_cap
            .apply(mf_chat::PreviewEvent {
                invocation: started.invocation.clone(),
                delta: mf_chat::PreviewDelta::SubAgent {
                    delta: mf_chat::SubAgentEventEnvelope {
                        call_path: vec![leaf_review_frame.clone()],
                        event: mf_chat::SubAgentEvent::RunStarted {
                            data: mf_chat::SubAgentRunStarted {
                                agent_name: "bash (review)".into(),
                                model: Some("reviewer-model".into()),
                                started_at: Some(1_000),
                            },
                        },
                    },
                },
            })
            .unwrap();
        leaf_cap
            .apply(mf_chat::PreviewEvent {
                invocation: started.invocation.clone(),
                delta: mf_chat::PreviewDelta::SubAgent {
                    delta: mf_chat::SubAgentEventEnvelope {
                        call_path: vec![leaf_review_frame],
                        event: mf_chat::SubAgentEvent::RunFinished {
                            data: mf_chat::SubAgentRunFinished {
                                status: "succeeded".into(),
                                error: None,
                                finished_at: Some(1_200),
                                duration_ms: Some(200),
                            },
                        },
                    },
                },
            })
            .unwrap();
        let mut transcript = super::super::transcript::Transcript::default();
        transcript.begin(100);
        let LiveMessages {
            messages,
            unmatched,
        } = live_messages(
            &started.invocation.turn_id,
            &leaf_cap.frame.segments,
            &executions,
            &leaf_cap.frame.subagents,
            &leaf_cap.frame.subagent_order,
            &persisted_runs,
            &view.subagent_cache,
        );
        assert_eq!(unmatched.len(), 1);
        render_tools(
            &mut transcript,
            "leaf-test",
            messages.into_iter().flat_map(|m| m.tools).chain(unmatched),
            &BTreeSet::new(),
            None,
        );
        let mut leaf_terminal = Terminal::new(TestBackend::new(100, 12)).unwrap();
        leaf_terminal
            .draw(|frame| {
                transcript.render_images(frame, frame.area(), 0, false);
            })
            .unwrap();
        let buffer = leaf_terminal.backend().buffer();
        let rendered_leaf = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered_leaf.contains("[+] [Running] Tool call bash [call-leaf]"),
            "{rendered_leaf}"
        );
        assert!(
            rendered_leaf.contains("Tool call researcher [call-persisted]"),
            "{rendered_leaf}"
        );

        controller.close().unwrap();
    }
}
