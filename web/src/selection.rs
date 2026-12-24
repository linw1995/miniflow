//! Simulated conversation-wide text selection for GPUI WebAssembly rendering.
//!
//! Because GPUI draws directly to a canvas rather than HTML DOM nodes, native browser
//! selection is unavailable. Every rendered text segment in the transcript (user prompts,
//! assistant Markdown paragraphs/headings/lists/quotes/tables/code blocks, tool arguments,
//! and tool outputs) registers its `TextLayout` and source text in reading order so mouse
//! dragging, double/triple clicks, `Cmd/Ctrl+C`, and right-click copy work seamlessly across
//! paragraphs and messages.

use gpui::{
    AnyElement, App, Bounds, CursorStyle, ElementId, HighlightStyle, InteractiveText, IntoElement,
    ParentElement, Pixels, Point, SharedString, Styled, StyledText, TextLayout, canvas, div, point,
    px,
};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    ops::Range,
    rc::Rc,
};

use ely_gpui_component::theme::ActiveTheme;

/// Stable reading-order key for one selectable text segment inside the conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SegmentKey {
    /// Stored message sequence (`i64`), or `i64::MAX` for the live turn lane.
    pub entry: i64,
    /// Visual top-to-bottom ordinal within `entry`.
    pub part: usize,
}

/// Logical document cursor inside a registered segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DocPoint {
    pub key: SegmentKey,
    pub byte: usize,
}

#[derive(Clone)]
struct SegmentMeta {
    text: SharedString,
    separator: &'static str,
}

#[derive(Default)]
struct State {
    anchor: Option<DocPoint>,
    head: Option<DocPoint>,
    dragging: bool,
    dragged: bool,
    suppress_link: bool,
    /// Fresh layouts registered during the current prepaint pass for visible items only.
    live_layouts: BTreeMap<SegmentKey, (Bounds<Pixels>, TextLayout, SharedString)>,
    /// Retained segment texts for the current session so extraction works across scrolled rows.
    text_cache: BTreeMap<SegmentKey, SegmentMeta>,
}

/// Shared handle to the active conversation text selection and per-frame layout registry.
#[derive(Clone, Default)]
pub struct TranscriptSelection {
    inner: Rc<RefCell<State>>,
}

/// Per-entry monotonic part counter used while rendering one transcript row or live lane.
pub struct EntryCursor {
    entry: i64,
    next_part: Cell<usize>,
    selection: TranscriptSelection,
}

impl EntryCursor {
    pub fn new(selection: TranscriptSelection, entry: i64) -> Self {
        Self {
            entry,
            next_part: Cell::new(0),
            selection,
        }
    }

    pub fn next_key(&self) -> SegmentKey {
        let part = self.next_part.get();
        self.next_part.set(part + 1);
        SegmentKey {
            entry: self.entry,
            part,
        }
    }

    pub fn selection(&self) -> &TranscriptSelection {
        &self.selection
    }

    /// Render a plain selectable text segment and register its layout for hit-testing.
    pub fn plain_text(
        &self,
        text: impl Into<SharedString>,
        separator: &'static str,
        cx: &App,
    ) -> AnyElement {
        self.styled_text(text.into(), Vec::new(), separator, cx)
    }

    /// Render a highlighted selectable text segment and register its layout for hit-testing.
    pub fn styled_text(
        &self,
        text: SharedString,
        highlights: Vec<(Range<usize>, HighlightStyle)>,
        separator: &'static str,
        cx: &App,
    ) -> AnyElement {
        let key = self.next_key();
        let (styled, layout) =
            self.selection
                .build_styled_text(key, text.clone(), highlights, separator, cx);
        let selection = self.selection.clone();
        div()
            .relative()
            .cursor(CursorStyle::IBeam)
            .child(styled)
            .child(
                canvas(
                    move |bounds, _window, _cx| {
                        selection.register_painted(key, bounds, layout.clone(), text.clone());
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .into_any_element()
    }

    /// Render a highlighted selectable text segment with clickable link ranges.
    pub fn interactive_text(
        &self,
        id: ElementId,
        text: SharedString,
        highlights: Vec<(Range<usize>, HighlightStyle)>,
        links: Vec<(Range<usize>, String)>,
        on_link: Rc<dyn Fn(&str)>,
        separator: &'static str,
        cx: &App,
    ) -> AnyElement {
        let key = self.next_key();
        let (styled, layout) =
            self.selection
                .build_styled_text(key, text.clone(), highlights, separator, cx);
        let paint_selection = self.selection.clone();
        let tracker = canvas(
            move |bounds, _window, _cx| {
                paint_selection.register_painted(key, bounds, layout.clone(), text.clone());
            },
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0();
        if links.is_empty() {
            return div()
                .relative()
                .cursor(CursorStyle::IBeam)
                .child(styled)
                .child(tracker)
                .into_any_element();
        }
        let (ranges, urls): (Vec<_>, Vec<_>) = links.into_iter().unzip();
        let selection = self.selection.clone();
        let interactive = InteractiveText::new(id, styled).on_click(ranges, move |ix, _, _| {
            if selection.take_suppress_link() {
                return;
            }
            if let Some(url) = urls.get(ix) {
                on_link(url);
            }
        });
        div()
            .relative()
            .cursor(CursorStyle::IBeam)
            .child(interactive)
            .child(tracker)
            .into_any_element()
    }
}

impl TranscriptSelection {
    pub fn cursor(&self, entry: i64) -> EntryCursor {
        EntryCursor::new(self.clone(), entry)
    }

    /// Called before `gpui::list` prepaints visible items each frame so stale off-screen
    /// hitboxes are dropped while `text_cache` stays intact for extraction.
    pub fn begin_paint(&self) {
        self.inner.borrow_mut().live_layouts.clear();
    }

    pub fn clear_selection(&self) {
        let mut state = self.inner.borrow_mut();
        state.anchor = None;
        state.head = None;
        state.dragging = false;
        state.dragged = false;
        state.suppress_link = false;
    }

    pub fn clear_session(&self) {
        let mut state = self.inner.borrow_mut();
        state.anchor = None;
        state.head = None;
        state.dragging = false;
        state.dragged = false;
        state.suppress_link = false;
        state.live_layouts.clear();
        state.text_cache.clear();
    }

    /// Evict cached live-lane texts before re-registering an updated live preview.
    pub fn reset_entry_cache(&self, entry: i64) {
        self.inner
            .borrow_mut()
            .text_cache
            .retain(|key, _| key.entry != entry);
    }

    pub fn has_selection(&self) -> bool {
        self.normalized().is_some()
    }

    fn take_suppress_link(&self) -> bool {
        let mut state = self.inner.borrow_mut();
        std::mem::take(&mut state.suppress_link)
    }

    fn normalized(&self) -> Option<(DocPoint, DocPoint)> {
        let state = self.inner.borrow();
        if !state.dragged {
            return None;
        }
        let a = state.anchor?;
        let b = state.head?;
        if a == b {
            return None;
        }
        if a < b { Some((a, b)) } else { Some((b, a)) }
    }

    fn range_for(&self, key: SegmentKey, len: usize) -> Option<Range<usize>> {
        let (start, end) = self.normalized()?;
        if key < start.key || key > end.key || len == 0 {
            return None;
        }
        let lo = if key == start.key {
            clamp_char_boundary_len(start.byte, len)
        } else {
            0
        };
        let hi = if key == end.key {
            clamp_char_boundary_len(end.byte, len)
        } else {
            len
        };
        (lo < hi).then_some(lo..hi)
    }

    fn register_painted(
        &self,
        key: SegmentKey,
        bounds: Bounds<Pixels>,
        layout: TextLayout,
        text: SharedString,
    ) {
        if bounds.size.width > px(0.) && bounds.size.height > px(0.) {
            self.inner
                .borrow_mut()
                .live_layouts
                .insert(key, (bounds, layout, text));
        }
    }

    fn build_styled_text(
        &self,
        key: SegmentKey,
        text: SharedString,
        base_highlights: Vec<(Range<usize>, HighlightStyle)>,
        separator: &'static str,
        cx: &App,
    ) -> (StyledText, TextLayout) {
        let sel_range = self.range_for(key, text.len()).map(|range| {
            let lo = clamp_char_boundary(&text, range.start);
            let hi = clamp_char_boundary(&text, range.end);
            lo..hi
        });
        let merged = merge_highlights(
            base_highlights,
            sel_range.filter(|r| !r.is_empty()),
            HighlightStyle {
                background_color: Some(cx.theme().colors.selection),
                ..Default::default()
            },
            text.len(),
        );
        let styled = if merged.is_empty() {
            StyledText::new(text.clone())
        } else {
            StyledText::new(text.clone()).with_highlights(merged)
        };
        let layout = styled.layout().clone();
        self.inner
            .borrow_mut()
            .text_cache
            .insert(key, SegmentMeta { text, separator });
        (styled, layout)
    }

    fn hit_test_inner(state: &State, pos: Point<Pixels>) -> Option<(DocPoint, SharedString)> {
        let mut laid_out: Vec<(SegmentKey, Bounds<Pixels>, &TextLayout, &SharedString)> = state
            .live_layouts
            .iter()
            .map(|(&key, (bounds, layout, text))| (key, *bounds, layout, text))
            .collect();
        if laid_out.is_empty() {
            return None;
        }

        // 1. Direct bounding-box hit.
        for &(key, bounds, layout, text) in &laid_out {
            if bounds.contains(&pos) {
                let byte = index_at(layout, pos).min(text.len());
                return Some((DocPoint { key, byte }, text.clone()));
            }
        }

        // 2. Horizontal band hit (pointer to the left/right of a bubble or between table columns).
        let mut best_band: Option<(f32, SegmentKey, Bounds<Pixels>, &TextLayout, &SharedString)> =
            None;
        for &(key, bounds, layout, text) in &laid_out {
            if pos.y >= bounds.top() && pos.y <= bounds.bottom() {
                let dx = if pos.x < bounds.left() {
                    f32::from(bounds.left() - pos.x)
                } else if pos.x > bounds.right() {
                    f32::from(pos.x - bounds.right())
                } else {
                    0.0
                };
                if best_band.as_ref().is_none_or(|best| dx < best.0) {
                    best_band = Some((dx, key, bounds, layout, text));
                }
            }
        }
        if let Some((_, key, bounds, layout, text)) = best_band {
            let clamped_x = if pos.x < bounds.left() {
                bounds.left()
            } else {
                (bounds.right() - px(1.)).max(bounds.left())
            };
            let byte = index_at(layout, point(clamped_x, pos.y)).min(text.len());
            return Some((DocPoint { key, byte }, text.clone()));
        }

        // 3. Vertical gap between segments (above first, below last, or between two blocks).
        laid_out.sort_by(|a, b| {
            f32::from(a.1.top())
                .total_cmp(&f32::from(b.1.top()))
                .then_with(|| a.0.cmp(&b.0))
        });
        let above = laid_out
            .iter()
            .rfind(|(_, bounds, _, _)| bounds.bottom() <= pos.y);
        let below = laid_out
            .iter()
            .find(|(_, bounds, _, _)| bounds.top() >= pos.y);
        match (above, below) {
            (Some(&(ak, ab, _, at)), Some(&(bk, bb, _, bt))) => {
                let dist_above = f32::from(pos.y - ab.bottom()).abs();
                let dist_below = f32::from(bb.top() - pos.y).abs();
                if dist_above <= dist_below {
                    Some((
                        DocPoint {
                            key: ak,
                            byte: at.len(),
                        },
                        at.clone(),
                    ))
                } else {
                    Some((DocPoint { key: bk, byte: 0 }, bt.clone()))
                }
            }
            (Some(&(ak, _, _, at)), None) => Some((
                DocPoint {
                    key: ak,
                    byte: at.len(),
                },
                at.clone(),
            )),
            (None, Some(&(bk, _, _, bt))) => Some((DocPoint { key: bk, byte: 0 }, bt.clone())),
            (None, None) => None,
        }
    }

    pub fn mouse_down(&self, pos: Point<Pixels>, click_count: usize, shift: bool) -> bool {
        let mut state = self.inner.borrow_mut();
        state.suppress_link = false;
        let Some((point, text)) = Self::hit_test_inner(&state, pos) else {
            let had = state.dragged;
            state.anchor = None;
            state.head = None;
            state.dragging = false;
            state.dragged = false;
            return had;
        };
        if click_count >= 3 {
            state.anchor = Some(DocPoint {
                key: point.key,
                byte: 0,
            });
            state.head = Some(DocPoint {
                key: point.key,
                byte: text.len(),
            });
            state.dragging = false;
            state.dragged = !text.is_empty();
            return true;
        }
        if click_count == 2 {
            let range = word_range_at(&text, point.byte);
            state.anchor = Some(DocPoint {
                key: point.key,
                byte: range.start,
            });
            state.head = Some(DocPoint {
                key: point.key,
                byte: range.end,
            });
            state.dragging = false;
            state.dragged = range.start < range.end;
            return true;
        }
        if shift && state.anchor.is_some() {
            state.head = Some(point);
            state.dragging = true;
            state.dragged = state.anchor != state.head;
            return true;
        }
        let had = state.dragged;
        state.anchor = Some(point);
        state.head = Some(point);
        state.dragging = true;
        state.dragged = false;
        had
    }

    pub fn mouse_move(&self, pos: Point<Pixels>, dragging: bool) -> bool {
        let mut state = self.inner.borrow_mut();
        if !state.dragging || !dragging {
            return false;
        }
        let Some((point, _)) = Self::hit_test_inner(&state, pos) else {
            return false;
        };
        if state.head == Some(point) {
            return false;
        }
        state.head = Some(point);
        if state.anchor != state.head {
            state.dragged = true;
        }
        true
    }

    pub fn mouse_up(&self) -> bool {
        let mut state = self.inner.borrow_mut();
        if !state.dragging {
            return false;
        }
        state.dragging = false;
        if state.dragged && state.anchor != state.head {
            state.suppress_link = true;
            true
        } else {
            state.anchor = None;
            state.head = None;
            state.dragged = false;
            false
        }
    }

    /// Extract the full selected text across all segments between `anchor` and `head`.
    pub fn extract_text(&self) -> Option<String> {
        let (start, end) = self.normalized()?;
        let state = self.inner.borrow();
        let mut out = String::new();
        let mut prev_entry: Option<i64> = None;
        for (&key, meta) in state.text_cache.range(start.key..=end.key) {
            let lo = if key == start.key {
                clamp_char_boundary(&meta.text, start.byte)
            } else {
                0
            };
            let hi = if key == end.key {
                clamp_char_boundary(&meta.text, end.byte)
            } else {
                meta.text.len()
            };
            if lo >= hi {
                continue;
            }
            let slice = &meta.text[lo..hi];
            if !out.is_empty() {
                if prev_entry.is_some_and(|prev| prev != key.entry) {
                    out.push_str("\n\n");
                } else {
                    out.push_str(meta.separator);
                }
            }
            out.push_str(slice);
            prev_entry = Some(key.entry);
        }
        if out.is_empty() { None } else { Some(out) }
    }
}

fn index_at(layout: &TextLayout, pos: Point<Pixels>) -> usize {
    match layout.index_for_position(pos) {
        Ok(ix) | Err(ix) => ix,
    }
}

fn clamp_char_boundary_len(index: usize, len: usize) -> usize {
    index.min(len)
}

fn clamp_char_boundary(text: &str, index: usize) -> usize {
    let mut i = index.min(text.len());
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn word_range_at(text: &str, byte: usize) -> Range<usize> {
    if text.is_empty() {
        return 0..0;
    }
    let idx = clamp_char_boundary(text, byte);
    let probe = if idx < text.len() {
        idx
    } else {
        text.char_indices().next_back().map_or(0, |(i, _)| i)
    };
    let Some(ch) = text[probe..].chars().next() else {
        return 0..0;
    };
    let class = char_word_class(ch);
    let mut start = probe;
    for (i, c) in text[..probe].char_indices().rev() {
        if char_word_class(c) == class {
            start = i;
        } else {
            break;
        }
    }
    let mut end = probe + ch.len_utf8();
    for (rel, c) in text[end..].char_indices() {
        if char_word_class(c) == class {
            end += rel + c.len_utf8();
        } else {
            break;
        }
    }
    start..end
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WordClass {
    Word,
    Space,
    Punct,
}

fn char_word_class(c: char) -> WordClass {
    if c.is_whitespace() {
        WordClass::Space
    } else if c.is_alphanumeric() || c == '_' {
        WordClass::Word
    } else {
        WordClass::Punct
    }
}

/// Merge arbitrary base highlights with an optional selection range into sorted,
/// non-overlapping GPUI highlight runs.
pub fn merge_highlights(
    base: Vec<(Range<usize>, HighlightStyle)>,
    selection: Option<Range<usize>>,
    selection_style: HighlightStyle,
    len: usize,
) -> Vec<(Range<usize>, HighlightStyle)> {
    if base.is_empty() && selection.is_none() {
        return Vec::new();
    }
    let mut cuts = Vec::with_capacity(base.len() * 2 + 2);
    for (range, _) in &base {
        let s = range.start.min(len);
        let e = range.end.min(len);
        if s < e {
            cuts.push(s);
            cuts.push(e);
        }
    }
    if let Some(sel) = &selection {
        let s = sel.start.min(len);
        let e = sel.end.min(len);
        if s < e {
            cuts.push(s);
            cuts.push(e);
        }
    }
    cuts.sort_unstable();
    cuts.dedup();
    let mut out: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    for pair in cuts.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if a >= b {
            continue;
        }
        let mut combined: Option<HighlightStyle> = None;
        for (range, style) in &base {
            if range.start <= a && range.end >= b {
                combined = Some(match combined {
                    Some(prev) => prev.highlight(*style),
                    None => *style,
                });
            }
        }
        if let Some(sel) = &selection
            && sel.start <= a
            && sel.end >= b
        {
            combined = Some(match combined {
                Some(prev) => {
                    let mut next = prev;
                    next.background_color = selection_style.background_color;
                    next
                }
                None => selection_style,
            });
        }
        if let Some(style) = combined {
            if let Some(last) = out.last_mut()
                && last.0.end == a
                && last.1 == style
            {
                last.0.end = b;
            } else {
                out.push((a..b, style));
            }
        }
    }
    out
}
