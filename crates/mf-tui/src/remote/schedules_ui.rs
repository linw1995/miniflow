//! Shared schedule formatting, state helpers, and modal presentation for `mf attach` TUIs.

use mf_protocol::schedules::{ScheduleDispatchStatus, ScheduleInfo, ScheduleState, ScheduleTarget};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
};
use std::time::{SystemTime, UNIX_EPOCH};

/// Current wall-clock time as Unix epoch milliseconds.
pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Sort schedules newest-first, matching `ScheduleHub::list` server ordering.
pub fn sort_schedules(schedules: &mut [ScheduleInfo]) {
    schedules.sort_by(|a, b| {
        b.created_at_ms
            .cmp(&a.created_at_ms)
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// Insert or replace a schedule in place while keeping canonical ordering.
pub fn upsert_schedule(schedules: &mut Vec<ScheduleInfo>, schedule: ScheduleInfo) {
    if let Some(existing) = schedules.iter_mut().find(|s| s.id == schedule.id) {
        *existing = schedule;
    } else {
        schedules.push(schedule);
    }
    sort_schedules(schedules);
}

/// Remove a schedule by ID, returning whether an entry was removed.
pub fn remove_schedule(schedules: &mut Vec<ScheduleInfo>, id: &str) -> bool {
    let before = schedules.len();
    schedules.retain(|s| s.id != id);
    schedules.len() != before
}

/// Count currently active schedules.
pub fn active_schedule_count(schedules: &[ScheduleInfo]) -> usize {
    schedules
        .iter()
        .filter(|s| s.state == ScheduleState::Active)
        .count()
}

/// Human-readable display label for a schedule (name when present, otherwise short ID).
pub fn schedule_display_name(schedule: &ScheduleInfo) -> String {
    match schedule.name.as_deref() {
        Some(name) if !name.trim().is_empty() => name.to_owned(),
        _ => short_schedule_id(&schedule.id).to_owned(),
    }
}

pub fn short_schedule_id(id: &str) -> &str {
    match id.char_indices().nth(14) {
        Some((idx, _)) => &id[..idx],
        None => id,
    }
}

pub fn schedule_state_tag(state: ScheduleState) -> (&'static str, Color) {
    match state {
        ScheduleState::Active => ("[act]", Color::Green),
        ScheduleState::Paused => ("[psd]", Color::Yellow),
        ScheduleState::Completed => ("[ok ]", Color::Cyan),
        ScheduleState::Expired => ("[exp]", Color::DarkGray),
    }
}

pub fn schedule_state_label(state: ScheduleState) -> (&'static str, Color) {
    match state {
        ScheduleState::Active => ("active", Color::Green),
        ScheduleState::Paused => ("paused", Color::Yellow),
        ScheduleState::Completed => ("completed", Color::Cyan),
        ScheduleState::Expired => ("expired", Color::DarkGray),
    }
}

pub fn dispatch_status_label(status: ScheduleDispatchStatus) -> (&'static str, Color) {
    match status {
        ScheduleDispatchStatus::Dispatched => ("dispatched", Color::Green),
        ScheduleDispatchStatus::Queued => ("queued", Color::Cyan),
        ScheduleDispatchStatus::SkippedBusy => ("skipped_busy", Color::Yellow),
        ScheduleDispatchStatus::MissedWindow => ("missed_window", Color::Red),
        ScheduleDispatchStatus::DispatchFailed => ("dispatch_failed", Color::Red),
    }
}

/// Format a millisecond timestamp relative to `now_ms` (e.g. `in 2h 15m`, `42s ago`, `now`).
pub fn format_relative_ms(target_ms: i64, now_ms: i64) -> String {
    let delta = target_ms.saturating_sub(now_ms);
    let abs_secs = delta.unsigned_abs() / 1_000;
    if abs_secs == 0 {
        return "now".to_owned();
    }
    let dur = format_compact_secs(abs_secs);
    if delta > 0 {
        format!("in {dur}")
    } else {
        format!("{dur} ago")
    }
}

fn format_compact_secs(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m {rem}s")
        }
    } else if secs < 86_400 {
        let hours = secs / 3_600;
        let mins = (secs % 3_600) / 60;
        if mins == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h {mins}m")
        }
    } else {
        let days = secs / 86_400;
        let hours = (secs % 86_400) / 3_600;
        if hours == 0 {
            format!("{days}d")
        } else {
            format!("{days}d {hours}h")
        }
    }
}

/// Format an epoch-millisecond timestamp in UTC (`YYYY-MM-DD HH:MM:SS UTC`).
pub fn format_timestamp_utc(ms: i64) -> String {
    match jiff::Timestamp::from_millisecond(ms) {
        Ok(ts) => ts.strftime("%Y-%m-%d %H:%M:%S UTC").to_string(),
        Err(_) => format!("{ms}ms"),
    }
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    let single_line: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let count = single_line.chars().count();
    if count <= max_chars {
        single_line
    } else {
        let keep = max_chars.saturating_sub(1);
        let prefix: String = single_line.chars().take(keep).collect();
        format!("{prefix}…")
    }
}

/// Render a single compact row for a schedule list.
pub fn schedule_list_item(
    schedule: &ScheduleInfo,
    now_ms: i64,
    show_flow: bool,
) -> ListItem<'static> {
    let (tag, tag_color) = schedule_state_tag(schedule.state);
    let label = truncate_text(&schedule_display_name(schedule), 22);
    let mut spans = vec![
        Span::styled(tag, Style::default().fg(tag_color)),
        Span::raw(" "),
    ];
    if show_flow {
        spans.push(Span::styled(
            format!("{:<12} ", truncate_text(&schedule.flow, 12)),
            Style::default().fg(Color::Cyan),
        ));
    }
    spans.push(Span::styled(
        label,
        Style::default().add_modifier(Modifier::BOLD),
    ));
    spans.push(Span::styled(
        format!("  {}", truncate_text(&schedule.expr, 24)),
        Style::default().fg(Color::DarkGray),
    ));
    if let Some(planned) = schedule.planned_fire_at_ms {
        spans.push(Span::raw(format!(
            "  {}",
            format_relative_ms(planned, now_ms)
        )));
    }
    let runs_label = if schedule.run_count == 1 {
        "  1 run".to_owned()
    } else {
        format!("  {} runs", schedule.run_count)
    };
    spans.push(Span::styled(
        runs_label,
        Style::default().fg(Color::DarkGray),
    ));
    if let Some(status) = schedule.last_status
        && matches!(
            status,
            ScheduleDispatchStatus::DispatchFailed
                | ScheduleDispatchStatus::MissedWindow
                | ScheduleDispatchStatus::SkippedBusy
        )
    {
        let (status_text, status_color) = dispatch_status_label(status);
        spans.push(Span::styled(
            format!("  [{status_text}]"),
            Style::default().fg(status_color),
        ));
    }
    ListItem::new(Line::from(spans))
}

fn detail_line(label: &str, value: impl Into<String>) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            format!("{label:<12} "),
            Style::default().fg(Color::DarkGray),
        ),
        Span::raw(value.into()),
    ])
}

/// Build rich detail lines for inspecting a selected schedule.
pub fn schedule_detail_lines(schedule: &ScheduleInfo, now_ms: i64) -> Vec<Line<'static>> {
    let (state_text, state_color) = schedule_state_label(schedule.state);
    let enabled_text = if schedule.enabled {
        "enabled"
    } else {
        "disabled"
    };
    let kind_label = match &schedule.target {
        ScheduleTarget::Workflow { .. } => "workflow",
        ScheduleTarget::Chat { .. } => "chat",
    };

    let mut lines = Vec::new();
    match schedule.name.as_deref().filter(|n| !n.trim().is_empty()) {
        Some(name) => lines.push(detail_line("Schedule", format!("{name} ({})", schedule.id))),
        None => lines.push(detail_line("ID", &schedule.id)),
    }
    lines.push(detail_line(
        "Flow",
        format!("{} ({kind_label})", schedule.flow),
    ));
    let runs_suffix = if schedule.run_count == 1 {
        "1 run".to_owned()
    } else {
        format!("{} runs", schedule.run_count)
    };
    lines.push(Line::from(vec![
        Span::styled(
            format!("{:<12} ", "State"),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(state_text, Style::default().fg(state_color)),
        Span::styled(
            format!(" ({enabled_text}) · {runs_suffix}"),
            Style::default().fg(Color::DarkGray),
        ),
    ]));

    let expr_display = match &schedule.timezone {
        Some(tz) => format!("{}  (tz: {tz})", schedule.expr),
        None => schedule.expr.clone(),
    };
    lines.push(detail_line("Expression", expr_display));

    if let Some(planned) = schedule.planned_fire_at_ms {
        lines.push(detail_line(
            "Next fire",
            format!(
                "{} ({})",
                format_timestamp_utc(planned),
                format_relative_ms(planned, now_ms)
            ),
        ));
    } else {
        lines.push(detail_line("Next fire", "-"));
    }

    if let (Some(start), Some(end)) = (schedule.next_window_start_ms, schedule.next_window_end_ms)
        && start != end
    {
        lines.push(detail_line(
            "Window",
            format!(
                "{} .. {}",
                format_timestamp_utc(start),
                format_timestamp_utc(end)
            ),
        ));
    }

    match &schedule.target {
        ScheduleTarget::Workflow { inputs } => {
            if inputs.is_empty() {
                lines.push(detail_line("Inputs", "(none)"));
            } else {
                let encoded = serde_json::to_string(inputs).unwrap_or_else(|_| "{}".into());
                lines.push(detail_line("Inputs", truncate_text(&encoded, 96)));
            }
        }
        ScheduleTarget::Chat {
            prompt,
            session_id,
            queue_if_busy,
        } => {
            lines.push(detail_line("Prompt", truncate_text(prompt, 96)));
            let session_desc = match session_id {
                Some(id) => format!("session:{id}"),
                None => "new session per fire".to_owned(),
            };
            let queue_desc = if *queue_if_busy { "yes" } else { "no" };
            lines.push(detail_line(
                "Chat target",
                format!("{session_desc} · queue_if_busy={queue_desc}"),
            ));
        }
    }

    if let Some(last_fire) = schedule.last_fire_at_ms {
        let mut spans = vec![
            Span::styled(
                format!("{:<12} ", "Last fire"),
                Style::default().fg(Color::DarkGray),
            ),
            Span::raw(format!(
                "{} ({})",
                format_timestamp_utc(last_fire),
                format_relative_ms(last_fire, now_ms)
            )),
        ];
        if let Some(status) = schedule.last_status {
            let (status_text, status_color) = dispatch_status_label(status);
            spans.push(Span::raw(" · "));
            spans.push(Span::styled(status_text, Style::default().fg(status_color)));
        }
        lines.push(Line::from(spans));
    } else if let Some(status) = schedule.last_status {
        let (status_text, status_color) = dispatch_status_label(status);
        lines.push(Line::from(vec![
            Span::styled(
                format!("{:<12} ", "Last status"),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(status_text, Style::default().fg(status_color)),
        ]));
    }

    if let Some(run_id) = &schedule.last_run_id {
        lines.push(detail_line("Last run", run_id));
    }
    if let Some(session_id) = &schedule.last_session_id {
        let session_text = match &schedule.last_turn_id {
            Some(turn_id) => format!("{session_id} (turn {turn_id})"),
            None => session_id.clone(),
        };
        lines.push(detail_line("Last session", session_text));
    }
    if let Some(error) = &schedule.last_error {
        lines.push(Line::from(vec![
            Span::styled(
                format!("{:<12} ", "Last error"),
                Style::default().fg(Color::Red),
            ),
            Span::styled(error.clone(), Style::default().fg(Color::Red)),
        ]));
    }

    lines
}

/// Render a reusable centered popup modal displaying schedules and selected schedule details.
#[allow(clippy::too_many_arguments)]
pub fn render_schedules_modal(
    frame: &mut Frame,
    area: Rect,
    schedules: &[ScheduleInfo],
    selected: usize,
    confirm_delete_id: Option<&str>,
    now_ms: i64,
    show_flow: bool,
    title_hint: &str,
    notice: Option<&str>,
) {
    let popup = centered_rect(area, 86, 78);
    frame.render_widget(Clear, popup);

    let [list_area, details_area] =
        Layout::vertical([Constraint::Percentage(48), Constraint::Percentage(52)]).areas(popup);

    let list_block = Block::default()
        .title(format!(" Schedules ({}) · {title_hint} ", schedules.len()))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));

    if schedules.is_empty() {
        frame.render_widget(
            Paragraph::new(vec![
                Line::from("No schedules configured."),
                Line::default(),
                Line::styled(
                    "Create schedules via POST /api/v1/schedules or builtin.server.schedule_create.",
                    Style::default().fg(Color::DarkGray),
                ),
            ])
            .block(list_block)
            .wrap(Wrap { trim: false }),
            list_area,
        );
    } else {
        let items: Vec<ListItem> = schedules
            .iter()
            .map(|s| schedule_list_item(s, now_ms, show_flow))
            .collect();
        let mut state = ListState::default();
        state.select(Some(selected.min(schedules.len() - 1)));
        let list = List::new(items)
            .block(list_block)
            .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
        frame.render_stateful_widget(list, list_area, &mut state);
    }

    let details_block = Block::default()
        .title(" Schedule Details ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray));

    let mut lines = Vec::new();
    if let Some(msg) = notice {
        lines.push(Line::styled(
            msg.to_owned(),
            Style::default().fg(Color::Yellow),
        ));
    }
    match schedules.get(selected.min(schedules.len().saturating_sub(1))) {
        Some(schedule) if !schedules.is_empty() => {
            if confirm_delete_id == Some(schedule.id.as_str()) {
                lines.push(Line::styled(
                    format!(
                        "Press 'd' again to permanently delete schedule `{}` (any other key cancels).",
                        schedule_display_name(schedule)
                    ),
                    Style::default()
                        .fg(Color::Red)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            lines.extend(schedule_detail_lines(schedule, now_ms));
        }
        _ => lines.push(Line::from("Select a schedule to inspect its details.")),
    }

    frame.render_widget(
        Paragraph::new(lines)
            .block(details_block)
            .wrap(Wrap { trim: false }),
        details_area,
    );
}

fn centered_rect(area: Rect, percent_x: u16, percent_y: u16) -> Rect {
    let vert = Layout::vertical([
        Constraint::Percentage((100 - percent_y) / 2),
        Constraint::Percentage(percent_y),
        Constraint::Percentage((100 - percent_y) / 2),
    ])
    .split(area);
    Layout::horizontal([
        Constraint::Percentage((100 - percent_x) / 2),
        Constraint::Percentage(percent_x),
        Constraint::Percentage((100 - percent_x) / 2),
    ])
    .split(vert[1])[1]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn sample_schedule(id: &str, created_at_ms: i64, state: ScheduleState) -> ScheduleInfo {
        ScheduleInfo {
            id: id.into(),
            name: Some(format!("Job {id}")),
            flow: "watcher".into(),
            expr: "@daily 09:00..11:00".into(),
            timezone: Some("Asia/Shanghai".into()),
            enabled: state == ScheduleState::Active,
            state,
            target: ScheduleTarget::Workflow {
                inputs: serde_json::Map::new(),
            },
            created_at_ms,
            updated_at_ms: created_at_ms,
            next_window_start_ms: Some(1_700_000_000_000),
            next_window_end_ms: Some(1_700_007_200_000),
            planned_fire_at_ms: Some(1_700_003_600_000),
            last_fire_at_ms: Some(1_699_990_000_000),
            last_run_id: Some("run-123".into()),
            last_session_id: None,
            last_turn_id: None,
            last_status: Some(ScheduleDispatchStatus::Dispatched),
            last_error: None,
            run_count: 3,
        }
    }

    #[test]
    fn sorts_upserts_and_removes_schedules_consistently() {
        let mut items = vec![
            sample_schedule("sched-old", 100, ScheduleState::Active),
            sample_schedule("sched-new", 200, ScheduleState::Paused),
        ];
        sort_schedules(&mut items);
        assert_eq!(items[0].id, "sched-new");
        assert_eq!(items[1].id, "sched-old");
        assert_eq!(active_schedule_count(&items), 1);

        let mut updated = sample_schedule("sched-old", 100, ScheduleState::Paused);
        updated.run_count = 4;
        upsert_schedule(&mut items, updated);
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].run_count, 4);

        upsert_schedule(
            &mut items,
            sample_schedule("sched-newest", 300, ScheduleState::Active),
        );
        assert_eq!(items[0].id, "sched-newest");

        assert!(remove_schedule(&mut items, "sched-new"));
        assert!(!remove_schedule(&mut items, "missing"));
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn formats_relative_times_and_timestamps() {
        let base = 1_700_000_000_000;
        assert_eq!(format_relative_ms(base + 500, base), "now");
        assert_eq!(format_relative_ms(base + 42_000, base), "in 42s");
        assert_eq!(format_relative_ms(base + 60_000, base), "in 1m");
        assert_eq!(format_relative_ms(base + 125_000, base), "in 2m 5s");
        assert_eq!(format_relative_ms(base + 7_200_000, base), "in 2h");
        assert_eq!(format_relative_ms(base + 7_260_000, base), "in 2h 1m");
        assert_eq!(format_relative_ms(base + 86_400_000, base), "in 1d");
        assert_eq!(format_relative_ms(base + 90_000_000, base), "in 1d 1h");
        assert_eq!(format_relative_ms(base - 300_000, base), "5m ago");
        assert_eq!(format_timestamp_utc(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(format_timestamp_utc(i64::MAX), format!("{}ms", i64::MAX));
        assert_eq!(truncate_text("short", 10), "short");
        assert_eq!(truncate_text("abcdefghij", 5), "abcd…");
    }

    #[test]
    fn renders_schedule_details_and_modal_for_workflow_and_chat_targets() {
        let now = 1_700_000_000_000;
        let mut wf = sample_schedule("sched-wf-1", 200, ScheduleState::Active);
        wf.run_count = 1;
        wf.target = ScheduleTarget::Workflow {
            inputs: serde_json::json!({ "entry.name": "daily" })
                .as_object()
                .unwrap()
                .clone(),
        };
        let mut expired = sample_schedule("sched-exp-1", 150, ScheduleState::Expired);
        expired.last_fire_at_ms = None;
        expired.last_status = Some(ScheduleDispatchStatus::MissedWindow);
        expired.planned_fire_at_ms = None;
        for (st, status) in [
            (ScheduleState::Active, ScheduleDispatchStatus::Dispatched),
            (ScheduleState::Paused, ScheduleDispatchStatus::Queued),
            (
                ScheduleState::Completed,
                ScheduleDispatchStatus::SkippedBusy,
            ),
            (ScheduleState::Expired, ScheduleDispatchStatus::MissedWindow),
        ] {
            let _ = schedule_state_tag(st);
            let _ = schedule_state_label(st);
            let _ = dispatch_status_label(status);
        }
        assert!(
            schedule_detail_lines(&wf, now)
                .iter()
                .any(|l| l.to_string().contains("entry.name"))
        );
        assert!(
            schedule_detail_lines(&expired, now)
                .iter()
                .any(|l| l.to_string().contains("missed_window"))
        );
        let _ = schedule_list_item(&expired, now, true);
        let mut chat = sample_schedule("sched-chat-1", 100, ScheduleState::Completed);
        chat.name = None;
        chat.flow = "assistant".into();
        chat.target = ScheduleTarget::Chat {
            prompt: "Summarize daily status".into(),
            session_id: Some("sess-42".into()),
            queue_if_busy: true,
        };
        chat.last_run_id = None;
        chat.last_session_id = Some("sess-42".into());
        chat.last_turn_id = Some("turn-7".into());
        chat.last_status = Some(ScheduleDispatchStatus::DispatchFailed);
        chat.last_error = Some("backend busy".into());
        chat.planned_fire_at_ms = None;

        let schedules = vec![wf, chat];
        let mut terminal = Terminal::new(TestBackend::new(110, 38)).unwrap();
        terminal
            .draw(|frame| {
                render_schedules_modal(
                    frame,
                    frame.area(),
                    &schedules,
                    1,
                    Some("sched-chat-1"),
                    now,
                    true,
                    "p: pause · d: delete · Esc: close",
                    Some("Refreshed"),
                );
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let text: String = (0..38)
            .map(|y| (0..110).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Schedules (2)"));
        assert!(text.contains("Job sched-wf-1"));
        assert!(text.contains("Summarize daily status"));
        assert!(text.contains("sess-42 (turn turn-7)"));
        assert!(text.contains("backend busy"));
        assert!(text.contains("permanently delete"));
        assert!(text.contains("Refreshed"));

        // Empty state modal renders cleanly.
        terminal
            .draw(|frame| {
                render_schedules_modal(
                    frame,
                    frame.area(),
                    &[],
                    0,
                    None,
                    now,
                    false,
                    "Esc: close",
                    None,
                );
            })
            .unwrap();
        let empty_buf = terminal.backend().buffer();
        let empty_text: String = (0..38)
            .map(|y| {
                (0..110)
                    .map(|x| empty_buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(empty_text.contains("No schedules configured."));
    }
}
