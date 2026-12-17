//! Picture-in-picture placement and motion, independent of workflow lifecycle state.

use super::{ExecutionPip, PipKey, centered_offset};
use crate::{
    graph::{GraphLayout, GraphView},
    receiver::ObservationReader,
    state::NodeObservation,
};
use mf_telemetry::identity::RunId;
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
    text::Span,
    widgets::{Block, Clear, Widget},
};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;

const MIN_WIDTH: u16 = 32;
const TILE_HEIGHT: u16 = 8;
const MIN_GRAPH_HEIGHT: u16 = 3;
pub const LINGER: Duration = Duration::from_millis(600);
pub const MOTION: Duration = Duration::from_millis(200);
const FRAME_INTERVAL: Duration = Duration::from_millis(32);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PipSurface {
    Graph,
    ChatOverview,
}

#[derive(Clone, Copy)]
pub struct PipScene<'a> {
    pub layout: &'a GraphLayout,
    pub nodes: &'a [NodeObservation],
    pub reader: &'a ObservationReader,
    pub elapsed_ns: u64,
}

#[derive(Default)]
pub struct PipGrid {
    surface: Option<(RunId, PipSurface)>,
    tiles: Vec<PipTile>,
}

impl PipGrid {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn frame_wait(&self, idle: Duration, now: Instant) -> Duration {
        self.tiles.iter().fold(idle, |wait, tile| {
            if now.saturating_duration_since(tile.entered) < MOTION {
                wait.min(FRAME_INTERVAL)
            } else if let Some(left) = tile.left {
                let until_exit = (left + LINGER).saturating_duration_since(now);
                wait.min(if until_exit.is_zero() {
                    FRAME_INTERVAL
                } else {
                    until_exit
                })
            } else {
                wait
            }
        })
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        surface: PipSurface,
        scene: PipScene<'_>,
        views: &[ExecutionPip<'_>],
        now: Instant,
    ) -> Vec<Rect> {
        let context = Some((scene.reader.run_id(), surface));
        if self.surface != context {
            self.tiles.clear();
            self.surface = context;
        }
        // The compact overview keeps orchestration folded even when there is only one active child.
        let eligible = if views.len() >= 2
            || (surface == PipSurface::ChatOverview
                && views
                    .first()
                    .is_some_and(|view| !scene.layout.node_path(view.display).is_empty()))
        {
            views
        } else {
            &[]
        };
        let slots = PipSlots::new(area);
        let visible = eligible.len().min(slots.capacity());
        let overflow = eligible.len() - visible;
        let desired = self.reconcile(&eligible[..visible], slots.capacity(), now);
        let count = self.tiles.len();
        self.tiles
            .iter_mut()
            .zip(desired)
            .zip(slots.areas(count))
            .enumerate()
            .map(|(index, ((tile, view), slot))| {
                if let Some(view) = view {
                    tile.title.clone_from(&view.title);
                    tile.paint_graph(view, scene, slot);
                }
                let rect = tile.occupied_area(slot, now);
                tile.draw(
                    frame,
                    rect,
                    slot.height,
                    if index + 1 == count { overflow } else { 0 },
                );
                rect
            })
            .collect()
    }

    fn reconcile<'a>(
        &mut self,
        active: &'a [ExecutionPip<'a>],
        capacity: usize,
        now: Instant,
    ) -> Vec<Option<&'a ExecutionPip<'a>>> {
        let mut wanted: BTreeMap<_, _> = active.iter().map(|view| (&view.key, view)).collect();
        let mut spare = capacity - active.len();
        let mut views = Vec::new();
        // Keep existing order through the hold period, but never use a slot needed by live work.
        self.tiles.retain_mut(|tile| {
            if tile
                .left
                .is_some_and(|left| now.saturating_duration_since(left) >= LINGER + MOTION)
            {
                return false;
            }
            if let Some(view) = wanted.remove(&tile.key) {
                tile.resume(now);
                views.push(Some(view));
            } else if spare > 0 {
                tile.left.get_or_insert(now);
                spare -= 1;
                views.push(None);
            } else {
                return false;
            }
            true
        });
        for view in active {
            if wanted.remove(&view.key).is_some() {
                self.tiles.push(PipTile::new(view, now));
                views.push(Some(view));
            }
        }
        views
    }
}

struct PipTile {
    key: PipKey,
    title: String,
    // Keep only the last painted viewport, not the invocation's observation history.
    graph: Buffer,
    entered: Instant,
    left: Option<Instant>,
}

impl PipTile {
    fn new(view: &ExecutionPip<'_>, now: Instant) -> Self {
        Self {
            key: view.key.clone(),
            title: view.title.clone(),
            graph: Buffer::default(),
            entered: now,
            left: None,
        }
    }

    fn resume(&mut self, now: Instant) {
        if let Some(left) = self.left.take()
            && let Some(exiting) = now.checked_duration_since(left + LINGER)
        {
            // Play the same curve forward from the current height when work returns mid-exit.
            self.entered = now - MOTION.saturating_sub(exiting);
        }
    }

    fn occupied_area(&self, slot: Rect, now: Instant) -> Rect {
        let animation = self
            .left
            .and_then(|left| now.checked_duration_since(left + LINGER))
            .map_or_else(
                || now.saturating_duration_since(self.entered),
                |exiting| MOTION.saturating_sub(exiting),
            );
        let progress = animation.min(MOTION).as_secs_f32() / MOTION.as_secs_f32();
        let height = 2 + (f32::from(slot.height - 2) * progress * (2.0 - progress)).round() as u16;
        Rect::new(slot.x, slot.bottom() - height, slot.width, height)
    }

    fn title_lines(&self, width: u16, full_height: u16) -> Vec<String> {
        let label = if self.left.is_some() {
            "Recent"
        } else {
            "Running"
        };
        let text_width = usize::from(width.saturating_sub(4));
        let max_extra = usize::from(
            full_height
                .saturating_sub(2)
                .saturating_sub(MIN_GRAPH_HEIGHT),
        );
        wrap_pip_title(
            &format!("{label}: {}", self.title),
            text_width,
            1 + max_extra,
        )
    }

    fn paint_graph(&mut self, view: &ExecutionPip<'_>, scene: PipScene<'_>, slot: Rect) {
        let header_rows = self
            .title_lines(slot.width, slot.height)
            .len()
            .saturating_sub(1) as u16;
        let inner_height = slot.height.saturating_sub(2).saturating_sub(header_rows);
        let area = Rect::new(0, 0, slot.width.saturating_sub(2), inner_height);
        self.graph.resize(area);
        self.graph.reset();
        let node = &scene.layout.nodes()[view.display];
        let offset = centered_offset(node.rect, (area.width, area.height));
        let scoped = view.observations(scene.layout, scene.nodes);
        GraphView::new(scene.layout)
            .reader(scene.reader)
            .nodes(scoped.as_deref().unwrap_or(scene.nodes))
            .selected(view.display)
            .offset(offset.0, offset.1)
            .elapsed_ns(scene.elapsed_ns)
            .render(area, &mut self.graph);
    }

    fn draw(&self, frame: &mut Frame<'_>, rect: Rect, full_height: u16, overflow: usize) {
        let color = if self.left.is_some() {
            Color::DarkGray
        } else {
            Color::Yellow
        };
        let lines = self.title_lines(rect.width, full_height);
        let mut block = Block::bordered().border_style(Style::default().fg(color));
        if let Some(first) = lines.first() {
            block = block.title(format!(" {first} "));
        }
        if overflow > 0 {
            block = block.title_bottom(format!(" +{overflow} more "));
        }
        let inner = block.inner(rect);
        frame.render_widget(Clear, rect);
        frame.render_widget(block, rect);
        let buffer = frame.buffer_mut();
        let title_style = Style::default().fg(color);
        let max_title_width = usize::from(inner.width.saturating_sub(2));
        let header_rows = (lines.len().saturating_sub(1) as u16).min(inner.height);
        for (row, line) in lines
            .iter()
            .skip(1)
            .take(usize::from(header_rows))
            .enumerate()
        {
            if max_title_width > 0 {
                buffer.set_stringn(
                    inner.x + 1,
                    inner.y + row as u16,
                    line,
                    max_title_width,
                    title_style,
                );
            }
        }
        let graph_y = inner.y + header_rows;
        let graph_height = inner.height.saturating_sub(header_rows);
        let width = inner.width.min(self.graph.area.width);
        for y in 0..graph_height.min(self.graph.area.height) {
            for x in 0..width {
                let cell = &self.graph[(x, y)];
                // Reflow can narrow a retained tile. Do not split a wide glyph at the new edge.
                if width == self.graph.area.width
                    || Span::raw(cell.symbol()).width() <= usize::from(width - x)
                {
                    buffer[(inner.x + x, graph_y + y)].clone_from(cell);
                }
            }
        }
    }
}

fn display_width(text: &str) -> usize {
    Span::raw(text).width()
}

fn sanitize_title(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

fn append_ellipsis(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if max_width == 1 {
        return "…".to_owned();
    }
    let budget = max_width - 1;
    let mut out = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        let width = display_width(grapheme);
        if used + width > budget {
            break;
        }
        out.push_str(grapheme);
        used += width;
    }
    while out.ends_with(char::is_whitespace) {
        out.pop();
    }
    out.push('…');
    out
}

fn wrap_pip_title(text: &str, max_width: usize, max_lines: usize) -> Vec<String> {
    if max_width == 0 || max_lines == 0 {
        return Vec::new();
    }
    let clean = sanitize_title(text);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if display_width(trimmed) <= max_width {
        return vec![trimmed.to_owned()];
    }

    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;
    let mut truncated = false;

    for word in trimmed.split_whitespace() {
        let word_width = display_width(word);
        let sep = usize::from(!current.is_empty());
        if current_width + sep + word_width <= max_width {
            if sep == 1 {
                current.push(' ');
            }
            current.push_str(word);
            current_width += sep + word_width;
            continue;
        }

        if !current.is_empty() && word_width <= max_width {
            if lines.len() + 1 == max_lines {
                truncated = true;
                break;
            }
            lines.push(std::mem::take(&mut current));
            current.push_str(word);
            current_width = word_width;
            continue;
        }

        let mut iter = word.graphemes(true).peekable();
        let mut need_sep = !current.is_empty();
        while let Some(&grapheme) = iter.peek() {
            let g_width = display_width(grapheme);
            if need_sep {
                if current_width + 1 + g_width <= max_width {
                    current.push(' ');
                    current_width += 1;
                    need_sep = false;
                } else {
                    if lines.len() + 1 == max_lines {
                        truncated = true;
                        break;
                    }
                    lines.push(std::mem::take(&mut current));
                    current_width = 0;
                    need_sep = false;
                }
            }
            if current_width + g_width <= max_width {
                current.push_str(grapheme);
                current_width += g_width;
                iter.next();
            } else if current.is_empty() {
                truncated = true;
                break;
            } else {
                if lines.len() + 1 == max_lines {
                    truncated = true;
                    break;
                }
                lines.push(std::mem::take(&mut current));
                current_width = 0;
            }
        }
        if truncated {
            break;
        }
    }

    if !current.is_empty() {
        lines.push(current);
    }
    if truncated && let Some(last) = lines.last_mut() {
        *last = append_ellipsis(last, max_width);
    }
    lines
}

struct PipSlots {
    area: Rect,
    columns: usize,
    rows: usize,
}

impl PipSlots {
    fn new(area: Rect) -> Self {
        Self {
            area,
            columns: usize::from(area.width / MIN_WIDTH),
            rows: usize::from(area.height.div_ceil(2) / TILE_HEIGHT),
        }
    }

    fn capacity(&self) -> usize {
        self.columns * self.rows
    }

    fn areas(&self, count: usize) -> impl Iterator<Item = Rect> + use<> {
        let area = self.area;
        let columns = if count == 0 {
            1
        } else {
            let ideal_columns = (1..=count)
                .find(|columns| *columns >= count.div_ceil(*columns))
                .unwrap_or(count);
            ideal_columns
                .max(count.div_ceil(self.rows))
                .min(self.columns)
        };
        let rows = count.div_ceil(columns);
        let column_width = area.width / columns as u16;
        let top = area.bottom() - rows as u16 * TILE_HEIGHT;
        (0..count).map(move |index| {
            let row = index / columns;
            let column = index % columns;
            let x = column as u16 * column_width;
            Rect::new(
                area.x + x,
                top + row as u16 * TILE_HEIGHT,
                if column + 1 == columns {
                    area.width - x
                } else {
                    column_width
                },
                TILE_HEIGHT,
            )
        })
    }
}

#[cfg(test)]
pub fn parallel_pip_areas(count: usize, area: Rect) -> (Vec<Rect>, usize) {
    if count < 2 {
        return (Vec::new(), 0);
    }
    let slots = PipSlots::new(area);
    let visible = count.min(slots.capacity());
    (slots.areas(visible).collect(), count - visible)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::PipSource;

    fn invocation(number: u64) -> ExecutionPip<'static> {
        ExecutionPip {
            key: PipKey::Call(Some(number), Vec::new(), "task".into()),
            display: 0,
            title: "task".into(),
            source: PipSource::Static,
        }
    }

    #[test]
    fn returning_tile_expands_from_its_current_height() {
        let mut grid = PipGrid::default();
        let views = [invocation(1)];
        let start = Instant::now();
        let idle = Duration::from_millis(100);
        let slot = Rect::new(0, 0, MIN_WIDTH, TILE_HEIGHT);
        grid.reconcile(&views, 2, start);
        assert_eq!(grid.frame_wait(idle, start), FRAME_INTERVAL);
        assert_eq!(grid.frame_wait(idle, start + MOTION), idle);

        let left = start + MOTION;
        grid.reconcile(&[], 2, left);
        assert_eq!(grid.frame_wait(idle, left), idle);
        let exit_start = left + LINGER;
        assert_eq!(
            grid.frame_wait(idle, exit_start - Duration::from_millis(10)),
            Duration::from_millis(10)
        );
        let returns = exit_start + MOTION * 3 / 4;
        let exiting = grid.tiles[0].occupied_area(slot, returns);
        assert!(exiting.height < slot.height);
        assert_eq!(grid.frame_wait(idle, returns), FRAME_INTERVAL);

        let present = grid.reconcile(&views, 2, returns);
        assert_eq!(present.len(), 1);
        assert!(present[0].is_some());
        assert_eq!(grid.tiles[0].occupied_area(slot, returns), exiting);
        assert_eq!(grid.tiles[0].occupied_area(slot, returns + MOTION), slot);
    }

    #[test]
    fn resize_and_new_invocations_give_live_tiles_priority_over_recent_ones() {
        let views = [invocation(1), invocation(2), invocation(3)];
        let mut grid = PipGrid::default();
        let start = Instant::now();
        grid.reconcile(&views[..2], 3, start);

        // All invocations share a title and display node, but only the first leaves.
        let left = start + MOTION;
        let presented = grid.reconcile(&views[1..], 3, left);
        assert_eq!(presented.len(), 3);
        assert!(presented[0].is_none());
        assert!(grid.tiles[1].key == views[1].key);
        assert_eq!(grid.tiles[1].entered, start);
        assert_eq!(grid.tiles[2].entered, left);

        let resized = grid.reconcile(&views[1..], 2, left + FRAME_INTERVAL);
        assert_eq!(resized.len(), 2);
        assert!(resized.iter().all(Option::is_some));
        assert!(grid.tiles[0].key == views[1].key);
        assert!(grid.tiles[1].key == views[2].key);
    }

    #[test]
    fn wrap_pip_title_wraps_long_words_cjk_and_truncates_with_ellipsis() {
        assert!(wrap_pip_title("Running: task", 0, 4).is_empty());
        assert!(wrap_pip_title("Running: task", 28, 0).is_empty());
        assert!(wrap_pip_title(" \n\t ", 28, 4).is_empty());
        assert_eq!(append_ellipsis("abc", 0), "");
        assert_eq!(append_ellipsis("abc", 1), "…");

        // Short title stays on one line.
        assert_eq!(
            wrap_pip_title("Running: first / source", 28, 4),
            vec!["Running: first / source"]
        );

        // Long route title wraps cleanly at word boundaries and sanitizes control chars.
        let wrapped = wrap_pip_title(
            "Running: agent · researcher\n→ reviewer → fact_checker",
            28,
            4,
        );
        assert_eq!(
            wrapped,
            vec!["Running: agent · researcher", "→ reviewer → fact_checker"]
        );
        assert!(wrapped.iter().all(|line| display_width(line) <= 28));

        // Unbroken identifiers wrap at grapheme boundaries (both mid-line and when current line is full).
        let unbroken = wrap_pip_title("Running: abcdefghijklmnopqrstuvwxyz0123456789", 20, 4);
        assert_eq!(
            unbroken,
            vec!["Running: abcdefghijk", "lmnopqrstuvwxyz01234", "56789"]
        );
        let full_then_long = wrap_pip_title("1234567890 abcdefghijkl", 10, 4);
        assert_eq!(full_then_long, vec!["1234567890", "abcdefghij", "kl"]);
        let full_then_long_capped = wrap_pip_title("1234567890 abcdefghijkl", 10, 1);
        assert_eq!(full_then_long_capped, vec!["123456789…"]);

        // CJK wide characters respect cell width and never split a glyph.
        let cjk = wrap_pip_title("Running: 中文长标题测试节点名称超宽换行", 16, 4);
        assert!(cjk.len() >= 2);
        assert!(cjk.iter().all(|line| display_width(line) <= 16));
        assert_eq!(
            cjk.concat().replace(' ', ""),
            "Running:中文长标题测试节点名称超宽换行"
        );

        // Exceeding max_lines truncates the final line with an ellipsis within width.
        let capped_words = wrap_pip_title("one two three four five", 9, 2);
        assert_eq!(capped_words.len(), 2);
        assert!(capped_words[1].ends_with('…'));
        assert!(display_width(&capped_words[1]) <= 9);

        let capped_long_word = wrap_pip_title("abcdefghijklmno", 6, 2);
        assert_eq!(capped_long_word, vec!["abcdef", "ghijk…"]);

        // A single 2-cell glyph with max_width == 1 terminates cleanly without looping.
        assert_eq!(wrap_pip_title("中", 1, 2), Vec::<String>::new());
    }

    #[test]
    fn wrapped_pip_title_renders_continuation_lines_and_preserves_graph_room() {
        use ratatui::{Terminal, backend::TestBackend};

        let start = Instant::now();
        let long_view = ExecutionPip {
            key: PipKey::Call(Some(1), Vec::new(), "leaf".into()),
            display: 0,
            title: "agent · researcher → reviewer → fact_checker".into(),
            source: PipSource::Static,
        };
        let mut tile = PipTile::new(&long_view, start);
        // Simulate a 5-row graph painted for a 2-line wrapped title inside a 32x8 tile.
        let graph_area = Rect::new(0, 0, MIN_WIDTH - 2, TILE_HEIGHT - 3);
        tile.graph.resize(graph_area);
        tile.graph.set_string(2, 1, "GRAPH_NODE", Style::default());

        let slot = Rect::new(0, 0, MIN_WIDTH, TILE_HEIGHT);
        let mut terminal = Terminal::new(TestBackend::new(MIN_WIDTH, TILE_HEIGHT)).unwrap();
        terminal
            .draw(|frame| tile.draw(frame, slot, slot.height, 2))
            .unwrap();

        let rendered: Vec<String> = (0..TILE_HEIGHT)
            .map(|y| {
                (0..MIN_WIDTH)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect();
        assert!(
            rendered[0].contains(" Running: agent · researcher "),
            "{rendered:?}"
        );
        assert!(
            rendered[1].contains("→ reviewer → fact_checker"),
            "{rendered:?}"
        );
        assert_eq!(
            terminal.backend().buffer()[(2, 1)].fg,
            Color::Yellow,
            "continuation title uses Running border color"
        );
        // Graph row 1 lands at inner.y (1) + header_rows (1) + 1 = row 3.
        assert!(rendered[3].contains("GRAPH_NODE"), "{rendered:?}");
        assert!(rendered[7].contains(" +2 more "), "{rendered:?}");

        // Retained tile renders Recent in DarkGray and survives mid-animation compact heights.
        tile.left = Some(start);
        for animated_height in [2_u16, 3, TILE_HEIGHT] {
            let animated = Rect::new(0, TILE_HEIGHT - animated_height, MIN_WIDTH, animated_height);
            terminal
                .draw(|frame| tile.draw(frame, animated, slot.height, 0))
                .unwrap();
        }
        assert_eq!(terminal.backend().buffer()[(2, 1)].fg, Color::DarkGray);
    }
}
