use crate::{
    images::Images,
    markdown::{Document, Position},
};
use ratatui::{Frame, layout::Rect, style::Style, text::Line};
use ratatui_image::picker::Picker;
use std::{
    collections::BTreeMap,
    io::{self, Write},
    ops::Range,
    path::PathBuf,
};

#[derive(Clone, Copy, PartialEq)]
pub enum Format {
    Markdown,
    Literal,
    Json,
}

#[derive(Default)]
struct Entry {
    document: Document,
    source: Option<(mf_chat::display::Text, Format)>,
    loaded: bool,
    laid_out: bool,
    height: usize,
    seen: bool,
}

impl Entry {
    fn evict_body(&mut self) {
        if self.source.is_some() {
            self.document = Document::default();
            self.loaded = false;
            self.laid_out = false;
        }
    }
}

#[derive(Default)]
pub struct Transcript {
    entries: BTreeMap<String, Entry>,
    order: Vec<String>,
    ends: Vec<usize>,
    width: u16,
    anchor: Option<(String, Position, usize)>,
    gaps: Vec<(usize, Range<i64>)>,
    pub history_demand: Option<Range<i64>>,
    pub viewport: Rect,
    rendered_top: usize,
    requested_scroll: usize,
    images: Images,
    #[cfg(test)]
    body_reads: usize,
}

impl Transcript {
    pub fn enable_images(&mut self, root: PathBuf, picker: Picker) -> io::Result<()> {
        self.images.enable(root, picker)
    }

    pub fn update_image_picker(&mut self, picker: Picker) {
        self.images.update_picker(picker);
    }

    pub fn clear(&mut self) {
        self.clear_images();
        self.entries.clear();
        self.clear_row_index();
        self.anchor = None;
        self.requested_scroll = 0;
        self.viewport = Rect::default();
        self.rendered_top = 0;
    }

    fn clear_row_index(&mut self) {
        self.order.clear();
        self.ends.clear();
        self.gaps.clear();
        self.history_demand = None;
    }

    pub fn evict_bodies(&mut self) {
        self.entries.values_mut().for_each(Entry::evict_body);
    }

    pub fn clear_images(&mut self) {
        self.images.clear();
    }

    pub fn flush_images(&mut self, writer: &mut dyn Write) -> io::Result<()> {
        self.images.poll();
        self.images.flush_retired(writer)
    }

    pub fn begin(&mut self, width: u16) {
        self.images.begin_frame();
        self.width = width;
        self.clear_row_index();
        for entry in self.entries.values_mut() {
            entry.seen = false;
            entry.laid_out = false;
        }
    }

    #[cfg(test)]
    pub fn markdown(&mut self, key: String, source: &str) {
        self.entries
            .entry(key.clone())
            .or_default()
            .document
            .update(source);
        self.push(key);
    }

    pub fn plain(&mut self, key: String, lines: Vec<Line<'static>>) {
        self.entries
            .entry(key.clone())
            .or_default()
            .document
            .plain(lines);
        self.push(key);
    }

    pub fn literal(&mut self, key: String, source: &str, style: Style) {
        self.entries
            .entry(key.clone())
            .or_default()
            .document
            .literal(source, style);
        self.push(key);
    }

    pub fn history_gap(&mut self, range: Range<i64>) {
        let key = format!("history-gap:{}", range.end);
        self.gaps.push((self.order.len(), range));
        // Keep this temporary row one line tall, even in a narrow split terminal.
        let label = "... more messages ...";
        self.plain(
            key,
            vec![Line::styled(
                &label[..label.len().min(self.width.into())],
                Style::default().fg(ratatui::style::Color::DarkGray),
            )],
        );
    }

    fn push(&mut self, key: String) {
        let entry = self.entries.get_mut(&key).unwrap();
        entry.source = None;
        entry.laid_out = true;
        entry.height = entry.document.layout_images(self.width, &mut self.images);
        self.register(key);
    }

    pub fn deferred(&mut self, key: String, text: &mf_chat::display::Text, format: Format) {
        let entry = self.entries.entry(key.clone()).or_default();
        if !entry
            .source
            .as_ref()
            .is_some_and(|(old, kind)| old == text && *kind == format)
        {
            entry.source = Some((text.clone(), format));
            entry.loaded = false;
            // Unknown bodies occupy a row until the viewport measures them. Keep the
            // previous height of a growing body so a reader's anchor need not jump.
            entry.height = entry.height.max(1);
        }
        self.register(key);
    }

    fn register(&mut self, key: String) {
        let entry = self.entries.get_mut(&key).unwrap();
        entry.seen = true;
        self.ends
            .push(self.ends.last().copied().unwrap_or_default() + entry.height);
        self.order.push(key);
    }

    fn measure(&mut self, index: usize) {
        let entry = self.entries.get_mut(&self.order[index]).unwrap();
        if entry.laid_out {
            return;
        }
        if !entry.loaded {
            #[cfg(test)]
            {
                self.body_reads += 1;
            }
            let (source, format) = entry.source.as_ref().expect("deferred document");
            match source.load() {
                Ok(text) => match format {
                    Format::Markdown => entry.document.update(&text),
                    Format::Literal => entry.document.literal(&text, Style::default()),
                    Format::Json => entry.document.json(&text),
                },
                Err(error) => entry.document.literal(
                    &format!("[Display unavailable: {error}]"),
                    Style::default().fg(ratatui::style::Color::Yellow),
                ),
            }
            entry.loaded = true;
        }
        let height = entry.document.layout_images(self.width, &mut self.images);
        if height != entry.height {
            for end in &mut self.ends[index..] {
                *end = *end - entry.height + height;
            }
            entry.height = height;
        }
        entry.laid_out = true;
    }

    pub fn focus(&mut self, key: &str) -> bool {
        let Some(entry) = self.entries.get(key) else {
            return false;
        };
        let position = match entry.document.row(0) {
            Some((position, _)) => position,
            None if entry.source.is_some() => Position::default(),
            None => return false,
        };
        self.anchor = Some((key.to_owned(), position, 0));
        self.requested_scroll = 1;
        true
    }

    pub fn row_at(&self, column: u16, row: u16) -> Option<(&str, Position, usize)> {
        if !self
            .viewport
            .contains(ratatui::layout::Position::new(column, row))
        {
            return None;
        }
        let inset = usize::from(row - self.viewport.y);
        let visual_row = self.rendered_top.saturating_add(inset);
        let (key, position, _) = self.row(visual_row)?;
        Some((key, position, inset))
    }

    pub fn anchor_row(&mut self, key: &str, position: Position, inset: usize) -> bool {
        if !self.entries.contains_key(key) {
            return false;
        }
        self.anchor = Some((key.to_owned(), position, inset));
        self.requested_scroll = 1;
        true
    }

    pub fn remap_anchor(&mut self, key_for: impl FnOnce(&str) -> Option<String>) {
        if let Some((key, _, _)) = &mut self.anchor
            && let Some(mapped) = key_for(key)
        {
            *key = mapped;
        }
    }

    pub fn is_empty(&self) -> bool {
        self.ends.last().copied().unwrap_or_default() == 0
    }

    fn row(&self, row: usize) -> Option<(&str, Position, &Line<'static>)> {
        let index = self.ends.partition_point(|end| *end <= row);
        let key = self.order.get(index)?;
        let start = index.checked_sub(1).map_or(0, |i| self.ends[i]);
        let (position, line) = self.entries[key].document.row(row - start)?;
        Some((key, position, line))
    }

    fn top(&mut self, height: u16, scroll: usize) -> usize {
        self.entries.retain(|_, entry| entry.seen);
        let anchor = self
            .anchor
            .as_ref()
            .and_then(|(key, position, inset)| {
                Some((
                    self.order.iter().position(|item| item == key)?,
                    *position,
                    *inset,
                ))
            })
            .filter(|_| scroll != 0);
        if let Some((index, _, _)) = anchor {
            self.measure(index);
        }
        // Measure from the reading position in the direction of travel. Following
        // the tail starts at the last body, not at page one. Heights of evicted
        // bodies are hints; resolve them before crossing them or painting rows.
        let (tail, top, visible) = loop {
            let total = self.ends.last().copied().unwrap_or_default();
            let tail = total.saturating_sub(height as usize);
            let origin = anchor.map_or(tail, |(index, position, inset)| {
                let start = index.checked_sub(1).map_or(0, |i| self.ends[i]);
                (start + self.entries[&self.order[index]].document.locate(position))
                    .saturating_sub(inset)
            });
            let old_scroll = if anchor.is_some() {
                self.requested_scroll
            } else {
                0
            };
            let top = if scroll >= old_scroll {
                origin.saturating_sub(scroll - old_scroll)
            } else {
                origin.saturating_add(old_scroll - scroll)
            }
            .min(tail);
            let first = self.ends.partition_point(|&end| end <= top);
            let end = self
                .ends
                .partition_point(|&end| end < top + height as usize)
                .saturating_add(1)
                .min(self.order.len());
            let origin_index = anchor.map_or(self.order.len().saturating_sub(1), |(i, _, _)| i);
            let range = first.min(origin_index)..end.max(origin_index + 1).min(self.order.len());
            let pending = |&i: &usize| !self.entries[&self.order[i]].laid_out;
            let next = if anchor.is_none() || scroll > old_scroll {
                range.rev().find(pending)
            } else {
                range.into_iter().find(pending)
            };
            match next {
                Some(i) => self.measure(i),
                None => break (tail, top, first..end),
            }
        };
        self.requested_scroll = if scroll == 0 { 0 } else { tail - top };
        self.anchor = if self.requested_scroll == 0 {
            None
        } else {
            // A gap disappears when its records arrive. Pin the first real row at or below top.
            let mut row = top;
            loop {
                let index = self.ends.partition_point(|end| *end <= row);
                if self.gaps.iter().any(|(gap, _)| *gap == index) {
                    row = self.ends[index];
                    continue;
                }
                break if row == top {
                    self.row(top)
                        .map(|(key, position, _)| (key.to_owned(), position, 0))
                } else {
                    self.order
                        .get(index)
                        .map(|key| (key.clone(), Position::default(), row - top))
                };
            }
        };
        let bottom = top + height as usize;
        let prefetch = (height as usize / 2).clamp(1, 12);
        self.history_demand = self.gaps.iter().find_map(|(index, range)| {
            let y = self.ends[*index].saturating_sub(1);
            if y < top.saturating_sub(prefetch) || y >= bottom + prefetch {
                return None;
            }
            let limit = super::PAGE_SIZE as i64;
            Some(
                if range.start == 0 || y <= top || self.requested_scroll == 0 {
                    range.start.max(range.end - limit)..range.end
                } else {
                    range.start..range.end.min(range.start.saturating_add(limit))
                },
            )
        });
        for (index, key) in self.order.iter().enumerate() {
            let entry = self.entries.get_mut(key).unwrap();
            if !visible.contains(&index) {
                entry.evict_body();
            }
        }
        top
    }

    pub fn render_images(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        scroll: usize,
        show_images: bool,
    ) -> usize {
        self.viewport = area;
        if area.is_empty() {
            self.rendered_top = 0;
            self.entries.retain(|_, entry| entry.seen);
            self.evict_bodies();
            return scroll;
        }
        let top = self.top(area.height, scroll);
        self.rendered_top = top;
        let mut offset = 0;
        while offset < area.height {
            let image = self
                .row(top + offset as usize)
                .and_then(|(key, position, _)| {
                    self.entries[key]
                        .document
                        .image(position)
                        .map(|(image, indent, height)| {
                            (image.clone(), indent, height, position.byte)
                        })
                });
            if let Some((image, indent, height, skip)) = image {
                let indent = indent.min(area.width.saturating_sub(1) as usize) as u16;
                let visible = height
                    .saturating_sub(skip)
                    .min((area.height - offset) as usize)
                    .max(1) as u16;
                let rect = Rect::new(
                    area.x + indent,
                    area.y + offset,
                    area.width.saturating_sub(indent),
                    visible,
                );
                if show_images {
                    self.images.request(&image, rect.width);
                    if self.images.render(&image, rect.width, frame, rect, skip) {
                        offset += visible;
                        continue;
                    }
                }
            }
            if let Some((_, _, line)) = self.row(top + offset as usize) {
                frame.render_widget(line, Rect::new(area.x, area.y + offset, area.width, 1));
            }
            offset += 1;
        }
        self.requested_scroll
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};
    use std::time::{Duration, Instant};

    fn screen(transcript: &Transcript, top: usize, height: usize) -> Vec<String> {
        (top..top + height)
            .filter_map(|row| transcript.row(row).map(|(_, _, line)| line.to_string()))
            .collect()
    }

    #[test]
    fn tool_focus_tolerates_not_yet_rendered_keys_and_anchors_existing_headers() {
        let mut transcript = Transcript::default();
        assert!(!transcript.focus("missing"));
        transcript.begin(20);
        transcript.literal(
            "tool".into(),
            "Tool result\none\ntwo\nthree",
            Style::default(),
        );
        assert_eq!(transcript.top(2, 0), 2);
        assert!(transcript.focus("tool"));
        assert_eq!(transcript.top(2, 1), 0);
        assert_eq!(screen(&transcript, 0, 1), ["Tool result"]);
    }

    #[test]
    fn rekeyed_group_keeps_a_focused_header_at_the_top() {
        let mut transcript = Transcript::default();
        transcript.begin(24);
        transcript.literal("prefix".into(), "earlier", Style::default());
        transcript.literal("anonymous".into(), "Tool call [index 0]", Style::default());
        transcript.literal("tail".into(), "one\ntwo\nthree", Style::default());
        assert!(transcript.focus("anonymous"));
        transcript.remap_anchor(|key| (key == "anonymous").then(|| "known".into()));
        transcript.begin(24);
        transcript.literal("prefix".into(), "earlier\nbefore", Style::default());
        transcript.literal("known".into(), "Tool call [known]", Style::default());
        transcript.literal("tail".into(), "one\ntwo\nthree\nfour", Style::default());
        let top = transcript.top(2, 1);
        assert_eq!(screen(&transcript, top, 1), ["Tool call [known]"]);
    }

    #[test]
    fn browsing_stays_anchored_while_tail_following_advances() {
        let mut transcript = Transcript::default();
        transcript.begin(20);
        transcript.literal(
            "reply".into(),
            "one\ntwo\nthree\nfour\nfive",
            Style::default(),
        );
        let top = transcript.top(2, 2);
        let before = screen(&transcript, top, 2);
        assert_eq!(before, ["two", "three"]);
        transcript.begin(20);
        transcript.literal(
            "reply".into(),
            "one\ntwo\nthree\nfour\nfive\nsix",
            Style::default(),
        );
        let top = transcript.top(2, 2);
        assert_eq!(screen(&transcript, top, 2), before);
        let top = transcript.top(2, 0);
        assert_eq!(screen(&transcript, top, 2), ["five", "six"]);
    }

    #[test]
    fn browsing_tracks_distance_to_the_growing_tail_and_survives_resize() {
        let mut transcript = Transcript::default();
        transcript.begin(20);
        transcript.literal(
            "reply".into(),
            "one\ntwo\nthree\nfour\nfive",
            Style::default(),
        );
        let top = transcript.top(2, 2);
        assert_eq!(screen(&transcript, top, 1), ["two"]);
        transcript.begin(20);
        transcript.literal(
            "reply".into(),
            "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight",
            Style::default(),
        );
        let top = transcript.top(2, 2);
        assert_eq!(screen(&transcript, top, 1), ["two"]);
        assert_eq!(transcript.requested_scroll, 5);
        let top = transcript.top(2, 4);
        assert_eq!(screen(&transcript, top, 1), ["three"]);
        transcript.begin(3);
        transcript.literal(
            "reply".into(),
            "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight",
            Style::default(),
        );
        let top = transcript.top(2, 4);
        assert_eq!(screen(&transcript, top, 1), ["thr"]);
    }

    #[test]
    fn canonical_replacements_and_session_changes_evict_obsolete_documents() {
        let mut transcript = Transcript::default();
        transcript.begin(40);
        transcript.markdown("preview:old-call".into(), "**draft**");
        transcript.top(10, 0);
        transcript.begin(40);
        transcript.markdown("final:old-call".into(), "**canonical**");
        transcript.top(10, 0);
        assert_eq!(transcript.entries.len(), 1);
        assert_eq!(screen(&transcript, 0, 10), ["canonical"]);
        transcript.begin(40);
        transcript.markdown("preview:new-call".into(), "new reply");
        transcript.top(10, 0);
        assert_eq!(transcript.entries.len(), 1);
        assert_eq!(screen(&transcript, 0, 10), ["new reply"]);
    }

    #[test]
    fn viewport_loads_only_intersecting_bodies_and_reloads_evicted_rows() {
        let mut expected = Vec::new();
        let messages = (0..64)
            .map(|id| {
                let lines: Vec<_> = (0..8)
                    .map(|line| format!("body-{id}: line-{line}"))
                    .collect();
                let content = lines.join("\n");
                expected.extend(lines);
                mf_chat::ChatMessage::User {
                    content,
                    metadata: None,
                }
            })
            .collect();
        let (bodies, warning) = mf_chat::display::stage(messages);
        assert!(warning.is_none());
        let mut t = Transcript::default();
        let frame = |t: &mut Transcript, scroll| {
            t.begin(32);
            for (id, body) in bodies.iter().enumerate() {
                t.deferred(format!("body-{id}"), body.content(), Format::Literal);
            }
            let top = t.top(3, scroll);
            screen(t, top, 3)
        };
        assert_eq!(frame(&mut t, 0), expected[509..]);
        assert_eq!(frame(&mut t, 0), expected[509..]);
        assert_eq!(
            t.body_reads, 1,
            "drawing the tail must not read preceding bodies or reread a hot body"
        );
        for distance in 1..=24 {
            let scroll = t.requested_scroll + 1;
            let end = expected.len() - distance;
            assert_eq!(frame(&mut t, scroll), expected[end - 3..end]);
            assert!(
                t.entries
                    .values()
                    .filter(|e| e.document.row(0).is_some())
                    .count()
                    <= 2
            );
        }
        assert!(t.entries["body-63"].document.row(0).is_none());
        let before = t.body_reads;
        assert_eq!(frame(&mut t, 0), expected[509..]);
        assert_eq!(
            t.body_reads,
            before + 1,
            "evicted tail must be fetched again"
        );
        t.evict_bodies();
        assert!(t.entries.values().all(|e| e.document.row(0).is_none()));
        assert!(t.focus("body-0"));
        assert_eq!(frame(&mut t, 1), expected[..3]);
        assert_eq!(
            t.body_reads,
            before + 2,
            "jumping to a key must not materialize the gap"
        );
    }

    #[test]
    fn transcript_offsets_are_not_limited_to_u16() {
        let mut transcript = Transcript::default();
        transcript.begin(10);
        let source = format!("{}last", "x\n".repeat(u16::MAX as usize + 1));
        transcript.literal("long".into(), &source, Style::default());
        let top = transcript.top(1, 0);
        assert!(top > u16::MAX as usize);
        assert_eq!(screen(&transcript, top, 1), ["last"]);
    }

    #[test]
    fn images_participate_in_scrolling_resizing_and_popup_visibility() {
        let root = tempfile::tempdir().unwrap();
        image::RgbImage::from_pixel(64, 128, image::Rgb([40u8, 120, 200]))
            .save(root.path().join("chart.png"))
            .unwrap();
        let mut picker = ratatui_image::picker::Picker::halfblocks();
        picker.set_protocol_type(ratatui_image::picker::ProtocolType::Kitty);
        let mut transcript = Transcript::default();
        transcript
            .enable_images(root.path().to_owned(), picker)
            .unwrap();
        let source = "Before\n\n![chart](chart.png)\n\nAfter";
        let mut terminal = Terminal::new(TestBackend::new(12, 5)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            transcript.begin(12);
            transcript.markdown("reply".into(), source);
            terminal
                .draw(|frame| {
                    transcript.render_images(frame, frame.area(), 0, true);
                })
                .unwrap();
            if terminal
                .backend()
                .buffer()
                .content
                .iter()
                .any(|cell| cell.symbol().contains('\u{10eeee}'))
            {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            terminal
                .backend()
                .buffer()
                .content
                .iter()
                .any(|cell| cell.symbol() == "A")
        );
        transcript.begin(12);
        transcript.markdown("reply".into(), source);
        terminal
            .draw(|frame| {
                transcript.render_images(frame, frame.area(), 0, false);
            })
            .unwrap();
        assert!(
            !terminal
                .backend()
                .buffer()
                .content
                .iter()
                .any(|cell| cell.symbol().contains('\u{10eeee}')
                    || cell.symbol().contains("\u{1b}_G"))
        );
        terminal
            .draw(|frame| {
                transcript.render_images(frame, frame.area(), 0, true);
            })
            .unwrap();
        assert!(
            terminal
                .backend()
                .buffer()
                .content
                .iter()
                .any(|cell| cell.symbol().contains('\u{10eeee}'))
        );
        std::fs::remove_file(root.path().join("chart.png")).unwrap();
        terminal.resize(Rect::new(0, 0, 4, 5)).unwrap();
        loop {
            transcript.begin(4);
            transcript.markdown("reply".into(), source);
            terminal
                .draw(|frame| {
                    transcript.render_images(frame, frame.area(), 0, true);
                })
                .unwrap();
            if terminal
                .backend()
                .buffer()
                .content
                .iter()
                .any(|cell| cell.symbol().contains('\u{10eeee}'))
            {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        transcript.clear_images();
        let mut cleanup = vec![];
        transcript.flush_images(&mut cleanup).unwrap();
        assert!(String::from_utf8(cleanup).unwrap().contains("a=d,d=I"));
    }

    #[test]
    fn clearing_a_session_drops_its_history_gap_index() {
        let mut t = Transcript::default();
        t.begin(32);
        t.history_gap(0..75);
        t.literal("old".into(), "old session", Style::default());
        t.top(2, 0);
        assert_eq!(t.history_demand, Some(25..75));

        t.clear();
        let top = t.top(2, 0);
        assert!(screen(&t, top, 2).is_empty());
        assert_eq!(t.history_demand, None);
    }

    #[test]
    fn history_gap_requests_older_records_and_prepending_keeps_current_line_anchored() {
        let mut t = Transcript::default();
        let older: Vec<_> = (0..12).map(|i| format!("old-{i}")).collect();
        let newer: Vec<_> = (0..12).map(|i| format!("new-{i}")).collect();

        // Start at the bottom of the newer range; the top gap is offscreen and not requested.
        let render_tail = |t: &mut Transcript, include_old: bool, scroll: usize| {
            t.begin(32);
            if !include_old {
                t.history_gap(0..120);
            } else {
                for (i, text) in older.iter().enumerate() {
                    t.literal(format!("old:{i}"), text, Style::default());
                }
            }
            for (i, text) in newer.iter().enumerate() {
                t.literal(format!("new:{i}"), text, Style::default());
            }
            let top = t.top(4, scroll);
            (top, screen(t, top, 4))
        };

        let (_, bottom) = render_tail(&mut t, false, 0);
        assert_eq!(bottom, ["new-8", "new-9", "new-10", "new-11"]);
        assert_eq!(t.history_demand, None);

        // Scroll to the very top so the gap row itself sits at viewport row 0.
        let (_, at_gap) = render_tail(&mut t, false, 100);
        assert_eq!(at_gap, ["... more messages ...", "new-0", "new-1", "new-2"]);
        assert_eq!(t.history_demand, Some(70..120));
        let scroll = t.requested_scroll;

        // Prepend the older records and remove the gap; new-0..new-2 stay on rows 1..3.
        let (_, after_prepend) = render_tail(&mut t, true, scroll);
        assert_eq!(after_prepend, ["old-11", "new-0", "new-1", "new-2"]);
        assert_eq!(t.history_demand, None);

        // Scrolling up by one line reveals old-10 smoothly.
        let next_scroll = t.requested_scroll + 1;
        let (_, up_one) = render_tail(&mut t, true, next_scroll);
        assert_eq!(up_one, ["old-10", "old-11", "new-0", "new-1"]);
    }

    #[test]
    fn interior_gap_fetches_nearest_edge_and_consecutive_gaps_pin_real_row() {
        let mut t = Transcript::default();
        t.begin(32);
        for i in 0..8 {
            t.literal(format!("head:{i}"), &format!("head-{i}"), Style::default());
        }
        t.history_gap(10..150);
        for i in 0..8 {
            t.literal(format!("tail:{i}"), &format!("tail-{i}"), Style::default());
        }
        // Viewing head rows with interior gap just below requests the start of the gap.
        let top = t.top(4, 100);
        assert_eq!(screen(&t, top, 4), ["head-0", "head-1", "head-2", "head-3"]);
        assert_eq!(t.history_demand, None);
        let top = t.top(4, t.requested_scroll - 3);
        assert_eq!(screen(&t, top, 4), ["head-3", "head-4", "head-5", "head-6"]);
        assert_eq!(t.history_demand, Some(10..60));

        // Consecutive gaps at top still anchor on the first real row below them.
        t.clear();
        t.begin(32);
        t.history_gap(0..50);
        t.history_gap(50..100);
        for i in 0..6 {
            t.literal(format!("row:{i}"), &format!("row-{i}"), Style::default());
        }
        let top = t.top(4, 100);
        assert_eq!(
            screen(&t, top, 4),
            [
                "... more messages ...",
                "... more messages ...",
                "row-0",
                "row-1"
            ]
        );
        let scroll = t.requested_scroll;
        // Both gaps resolve to empty sequence holes: no panic, row-0 stays visible.
        t.begin(32);
        for i in 0..6 {
            t.literal(format!("row:{i}"), &format!("row-{i}"), Style::default());
        }
        let top = t.top(4, scroll);
        assert_eq!(screen(&t, top, 4), ["row-0", "row-1", "row-2", "row-3"]);
    }

    #[test]
    fn row_at_and_anchor_row_follow_viewport_origin_scroll_and_clear() {
        let mut t = Transcript::default();
        let area = Rect::new(5, 3, 20, 4);
        let mut terminal = Terminal::with_options(
            TestBackend::new(30, 12),
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(area),
            },
        )
        .unwrap();
        let draw_rows = |t: &mut Transcript, terminal: &mut Terminal<_>, extra: bool, scroll| {
            t.begin(area.width);
            for i in 0..6 {
                t.literal(format!("row:{i}"), &format!("row-{i}"), Style::default());
                if extra && i == 3 {
                    t.literal("body".into(), "b0\nb1\nb2\nb3\nb4", Style::default());
                }
            }
            let mut next = 0;
            terminal
                .draw(|frame| {
                    next = t.render_images(frame, area, scroll, false);
                })
                .unwrap();
            next
        };

        assert_eq!(draw_rows(&mut t, &mut terminal, false, 0), 0);
        // Outside viewport bounds returns None.
        for (x, y) in [(4, 3), (5, 2), (25, 3), (5, 7)] {
            assert_eq!(t.row_at(x, y), None);
        }
        // Tail shows row:2..=row:5 at viewport rows 3..=6.
        let (key, pos, inset) = t.row_at(5, 4).unwrap();
        assert_eq!(key, "row:3");
        assert_eq!(inset, 1);
        assert!(!t.anchor_row("missing", pos, inset));
        assert!(t.anchor_row("row:3", pos, inset));

        // Expanding below row:3 keeps row:3 at inset 1 (screen row 4).
        let scroll = draw_rows(&mut t, &mut terminal, true, 1);
        assert!(scroll > 0);
        assert_eq!(t.row_at(5, 3).map(|(k, _, _)| k), Some("row:2"));
        assert_eq!(t.row_at(5, 4).map(|(k, _, _)| k), Some("row:3"));
        assert_eq!(t.row_at(5, 5).map(|(k, _, _)| k), Some("body"));

        // Clearing resets viewport and rendered top so stale coordinates cannot match.
        t.clear();
        assert_eq!(t.row_at(5, 4), None);
    }
}
