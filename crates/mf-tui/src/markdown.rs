//! Cached Markdown presentation, independent of chat persistence and terminal I/O.

use crate::images::{ImageRef, Images};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use std::{ops::Range, sync::LazyLock};
use syntect::{
    easy::HighlightLines,
    highlighting::{FontStyle, HighlightState, Theme, ThemeSet},
    parsing::{ParseState, SyntaxSet},
};

const MAX_HIGHLIGHT_LINE_BYTES: usize = 16 * 1024;
static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_newlines);
static THEME: LazyLock<Theme> = LazyLock::new(|| {
    ThemeSet::load_defaults()
        .themes
        .remove("base16-ocean.dark")
        .unwrap()
});

pub fn safe(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\t' {
            result.push_str("    ");
        } else if c.is_control() && c != '\n' {
            result.extend(c.escape_default());
        } else {
            result.push(c);
        }
    }
    result
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    pub block_start: usize,
    pub line: usize,
    pub byte: usize,
    pub gap: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct DocumentLine {
    pub block_index: usize,
    /// `false` for the blank gap row preceding `block_index` (when `block_index > 0`),
    /// `true` for actual content lines in `block.lines[line_index]`.
    pub is_content: bool,
    pub line_index: usize,
}

pub struct VisualRow {
    pub byte: usize,
    pub byte_end: usize,
    pub indent: usize,
    pub line: Line<'static>,
}

#[derive(Default)]
struct CachedLine {
    text: Line<'static>,
    width: Option<u16>,
    rows: Vec<VisualRow>,
    continuation: usize,
    image: Option<ImageSlot>,
    image_revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ImageSlot {
    reference: ImageRef,
    indent: usize,
}

impl CachedLine {
    fn layout(&mut self, width: u16, images: &mut Images) {
        if width == 0 {
            self.rows.clear();
            self.width = Some(0);
            return;
        }
        if let Some(image) = &self.image {
            if self.width == Some(width) && self.image_revision == images.revision() {
                return;
            }
            let indent = image.indent.min(width.saturating_sub(1) as usize);
            let presentation =
                images.prepare(&image.reference, width.saturating_sub(indent as u16));
            let mut caption = presentation.caption;
            caption.spans.insert(0, Span::raw(" ".repeat(indent)));
            self.rows = if presentation.ready || presentation.height > 1 {
                (0..presentation.height)
                    .map(|row| VisualRow {
                        byte: row,
                        byte_end: row,
                        indent: 0,
                        line: if row == 0 {
                            caption.clone()
                        } else {
                            Line::default()
                        },
                    })
                    .collect()
            } else {
                wrap(&caption, width, indent)
            };
            for (index, row) in self.rows.iter_mut().enumerate() {
                row.byte = index;
                row.byte_end = index;
            }
            self.width = Some(width);
            self.image_revision = images.revision();
            return;
        }
        if self.width != Some(width) {
            self.rows = wrap(&self.text, width, self.continuation);
            self.width = Some(width);
        }
    }
}

#[derive(Default)]
struct Block {
    source: Range<usize>,
    events: Vec<Event<'static>>,
    code: Vec<CodeCache>,
    lines: Vec<CachedLine>,
    height: usize,
    width: Option<u16>,
    dirty: bool,
    line_ends: Vec<usize>,
    image_revision: u64,
}

impl Block {
    fn update(&mut self, events: Vec<Event<'static>>) {
        if self.events == events {
            return;
        }
        let rendered = render(&events, &mut self.code);
        self.events = events;
        self.set_lines(rendered.lines);
        for (index, line) in self.lines.iter_mut().enumerate() {
            let continuation = rendered
                .continuations
                .get(&index)
                .copied()
                .unwrap_or_default();
            if line.continuation != continuation {
                line.continuation = continuation;
                line.width = None;
                self.dirty = true;
            }
            let image = rendered.images.get(&index).cloned();
            if line.image != image {
                line.image = image;
                line.width = None;
                self.dirty = true;
            }
        }
    }

    fn set_lines(&mut self, lines: Vec<Line<'static>>) {
        self.dirty |= self.lines.len() != lines.len();
        self.lines.truncate(lines.len());
        for (index, text) in lines.into_iter().enumerate() {
            if let Some(line) = self.lines.get_mut(index) {
                if line.text != text {
                    self.dirty = true;
                    *line = CachedLine {
                        text,
                        ..Default::default()
                    };
                }
            } else {
                self.dirty = true;
                self.lines.push(CachedLine {
                    text,
                    ..Default::default()
                });
            }
        }
    }

    fn layout(&mut self, width: u16, images: &mut Images) {
        if self.width == Some(width) && !self.dirty && self.image_revision == images.revision() {
            return;
        }
        self.width = Some(width);
        self.image_revision = images.revision();
        self.dirty = false;
        self.height = 0;
        self.line_ends.clear();
        for line in &mut self.lines {
            line.layout(width, images);
            self.height += line.rows.len();
            self.line_ends.push(self.height);
        }
    }
}

#[derive(Default)]
enum Source {
    #[default]
    Plain,
    Markdown(String),
    Literal(String, Style),
    Json(Box<CodeCache>),
}

#[derive(Default)]
pub struct Document {
    source: Source,
    blocks: Vec<Block>,
    ends: Vec<usize>,
    #[cfg(test)]
    parses: usize,
}

impl Document {
    pub fn update(&mut self, source: &str) {
        if matches!(&self.source, Source::Markdown(previous) if previous == source) {
            return;
        }
        self.source = Source::Markdown(source.to_owned());
        #[cfg(test)]
        {
            self.parses += 1;
        }
        // Parse the whole changed message so late reference definitions and container
        // changes invalidate earlier blocks correctly. Reuse semantic blocks afterwards.
        let parser = Parser::new_ext(
            source,
            Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_TABLES,
        );
        let mut depth = 0usize;
        let mut events = vec![];
        let mut range = 0..0;
        let mut index = 0;
        for (event, span) in parser.into_offset_iter() {
            if events.is_empty() {
                range = span.clone();
            }
            range.end = range.end.max(span.end);
            match &event {
                Event::Start(_) => depth += 1,
                Event::End(_) => depth = depth.saturating_sub(1),
                _ => {}
            }
            events.push(event.into_static());
            if depth == 0 {
                if index == self.blocks.len() {
                    self.blocks.push(Block::default());
                }
                let block = &mut self.blocks[index];
                block.source = range.clone();
                block.update(std::mem::take(&mut events));
                index += 1;
            }
        }
        self.blocks.truncate(index);
    }

    pub fn plain(&mut self, lines: Vec<Line<'static>>) {
        self.source = Source::Plain;
        self.blocks.resize_with(1, Block::default);
        let block = &mut self.blocks[0];
        block.source = 0..0;
        block.events.clear();
        block.code.clear();
        block.set_lines(lines);
        for line in &mut block.lines {
            if line.image.take().is_some() || line.continuation != 0 {
                line.continuation = 0;
                line.width = None;
                block.dirty = true;
            }
        }
    }

    pub fn literal(&mut self, source: &str, style: Style) {
        if matches!(&self.source, Source::Literal(previous, prev_style) if previous == source && *prev_style == style)
        {
            return;
        }
        self.plain(
            safe(source)
                .split('\n')
                .map(|line| Line::styled(line.to_owned(), style))
                .collect(),
        );
        self.source = Source::Literal(source.to_owned(), style);
    }

    pub fn json(&mut self, source: &str) {
        if matches!(&self.source, Source::Json(cache) if cache.source == source) {
            return;
        }
        let mut cache = match std::mem::take(&mut self.source) {
            Source::Json(cache) => cache,
            _ => Box::default(),
        };
        let mut lines = cache.update("json", source);
        if source.is_empty() || source.ends_with('\n') {
            lines.push(Line::default());
        }
        self.plain(lines);
        self.source = Source::Json(cache);
    }

    #[cfg(test)]
    pub fn layout(&mut self, width: u16) -> usize {
        self.layout_images(width, &mut Images::default())
    }

    pub fn layout_images(&mut self, width: u16, images: &mut Images) -> usize {
        self.ends.clear();
        let mut height = 0;
        for (index, block) in self.blocks.iter_mut().enumerate() {
            block.layout(width, images);
            height += block.height + usize::from(index > 0);
            self.ends.push(height);
        }
        height
    }

    pub fn image(&self, position: Position) -> Option<(&ImageRef, usize, usize)> {
        if position.gap {
            return None;
        }
        let block = self
            .blocks
            .iter()
            .find(|block| block.source.start == position.block_start)?;
        let line = block.lines.get(position.line)?;
        let image = line.image.as_ref()?;
        Some((&image.reference, image.indent, line.rows.len()))
    }

    pub fn row(&self, row: usize) -> Option<(Position, &Line<'static>)> {
        let (position, _, visual) = self.row_details(row)?;
        Some((position, &visual.line))
    }

    pub fn row_details(&self, row: usize) -> Option<(Position, DocumentLine, &VisualRow)> {
        let block_index = self.ends.partition_point(|end| *end <= row);
        let block = self.blocks.get(block_index)?;
        let start = block_index.checked_sub(1).map_or(0, |i| self.ends[i]);
        let mut offset = row - start;
        if block_index > 0 {
            if offset == 0 {
                static EMPTY: LazyLock<VisualRow> = LazyLock::new(|| VisualRow {
                    byte: 0,
                    byte_end: 0,
                    indent: 0,
                    line: Line::default(),
                });
                return Some((
                    Position {
                        block_start: block.source.start,
                        gap: true,
                        ..Default::default()
                    },
                    DocumentLine {
                        block_index,
                        is_content: false,
                        line_index: 0,
                    },
                    &EMPTY,
                ));
            }
            offset -= 1;
        }
        let line_index = block.line_ends.partition_point(|end| *end <= offset);
        let line = block.lines.get(line_index)?;
        let line_start = line_index.checked_sub(1).map_or(0, |i| block.line_ends[i]);
        let visual = line.rows.get(offset - line_start)?;
        Some((
            Position {
                block_start: block.source.start,
                line: line_index,
                byte: visual.byte,
                gap: false,
            },
            DocumentLine {
                block_index,
                is_content: true,
                line_index,
            },
            visual,
        ))
    }

    pub fn logical_lines(&self) -> Vec<(DocumentLine, String)> {
        let mut out = Vec::new();
        for (block_index, block) in self.blocks.iter().enumerate() {
            if block_index > 0 {
                out.push((
                    DocumentLine {
                        block_index,
                        is_content: false,
                        line_index: 0,
                    },
                    String::new(),
                ));
            }
            for (line_index, line) in block.lines.iter().enumerate() {
                let text: String = line
                    .text
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect();
                out.push((
                    DocumentLine {
                        block_index,
                        is_content: true,
                        line_index,
                    },
                    text,
                ));
            }
        }
        out
    }

    pub fn locate(&self, position: Position) -> usize {
        let index = self
            .blocks
            .partition_point(|block| block.source.start <= position.block_start)
            .saturating_sub(1);
        let Some(block) = self.blocks.get(index) else {
            return self
                .ends
                .last()
                .copied()
                .unwrap_or_default()
                .saturating_sub(1);
        };
        let start = index.checked_sub(1).map_or(0, |i| self.ends[i]);
        if position.gap {
            return start;
        }
        let Some(line) = block.lines.get(position.line) else {
            return self.ends[index].saturating_sub(1);
        };
        start
            + usize::from(index > 0)
            + position
                .line
                .checked_sub(1)
                .map_or(0, |i| block.line_ends[i])
            + line
                .rows
                .partition_point(|row| row.byte <= position.byte)
                .saturating_sub(1)
    }
}

fn push_span(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut().filter(|last| last.style == style) {
        last.content.to_mut().push_str(text);
    } else {
        spans.push(Span::styled(text.to_owned(), style));
    }
}

fn wrap(line: &Line<'static>, width: u16, continuation: usize) -> Vec<VisualRow> {
    if width == 0 {
        return vec![];
    }
    let graphemes: Vec<_> = line.styled_graphemes(Style::default()).collect();
    let mut result = vec![];
    let mut start = 0;
    let mut byte = 0;
    while start < graphemes.len() {
        let indent = if start == 0 {
            0
        } else {
            continuation.min(width.saturating_sub(1) as usize)
        };
        let mut end = start;
        let mut cells = indent;
        let mut boundary = None;
        let mut has_text = false;
        while end < graphemes.len() {
            let next = Span::raw(graphemes[end].symbol).width();
            if cells + next > width as usize {
                break;
            }
            cells += next;
            end += 1;
            let whitespace = graphemes[end - 1].symbol.chars().all(char::is_whitespace);
            if whitespace && has_text {
                boundary = Some(end);
            }
            has_text |= !whitespace;
        }
        if end < graphemes.len()
            && let Some(boundary) = boundary
        {
            end = boundary;
        }
        let mut spans = if indent == 0 {
            vec![]
        } else {
            vec![Span::raw(" ".repeat(indent))]
        };
        let row_byte = byte;
        if end == start {
            // A wide grapheme cannot fit in a one-cell viewport.
            push_span(&mut spans, "�", graphemes[start].style);
            byte += graphemes[start].symbol.len();
            end += 1;
        } else {
            for grapheme in &graphemes[start..end] {
                push_span(&mut spans, grapheme.symbol, grapheme.style);
                byte += grapheme.symbol.len();
            }
        }
        result.push(VisualRow {
            byte: row_byte,
            byte_end: byte,
            indent,
            line: Line::from(spans),
        });
        start = end;
    }
    if result.is_empty() {
        result.push(VisualRow {
            byte: 0,
            byte_end: 0,
            indent: 0,
            line: Line::default(),
        });
    }
    result
}

/// Map a screen column offset within `visual` to `(byte_start, byte_end)` in the logical line.
pub fn visual_row_point(visual: &VisualRow, col_offset: usize) -> (usize, usize) {
    if visual.byte >= visual.byte_end {
        return (visual.byte, visual.byte);
    }
    if col_offset < visual.indent {
        return (visual.byte, visual.byte);
    }
    let mut graphemes = visual.line.styled_graphemes(Style::default()).peekable();
    let mut cell = 0usize;
    while cell < visual.indent {
        let Some(g) = graphemes.next() else {
            return (visual.byte, visual.byte);
        };
        cell += Span::raw(g.symbol).width();
    }
    let mut byte = visual.byte;
    while let Some(g) = graphemes.next() {
        let width = Span::raw(g.symbol).width();
        let next_byte = if graphemes.peek().is_none() {
            visual.byte_end
        } else {
            (byte + g.symbol.len()).min(visual.byte_end)
        };
        if col_offset < cell + width.max(1) {
            return (byte, next_byte);
        }
        cell += width;
        byte = next_byte;
    }
    (visual.byte_end, visual.byte_end)
}

/// Map a selected byte range on the logical line to screen columns within `visual`.
pub fn visual_row_highlight_cols(
    visual: &VisualRow,
    selection: Range<usize>,
    max_width: u16,
) -> Option<Range<u16>> {
    if selection.is_empty() || visual.byte >= visual.byte_end || max_width == 0 {
        return None;
    }
    let hl_start = selection.start.max(visual.byte);
    let hl_end = selection.end.min(visual.byte_end);
    if hl_start >= hl_end {
        return None;
    }
    let mut graphemes = visual.line.styled_graphemes(Style::default()).peekable();
    let mut cell = 0usize;
    while cell < visual.indent {
        let g = graphemes.next()?;
        cell += Span::raw(g.symbol).width();
    }
    let mut byte = visual.byte;
    let mut min_col: Option<usize> = None;
    let mut max_col = 0usize;
    while let Some(g) = graphemes.next() {
        let width = Span::raw(g.symbol).width();
        let next_byte = if graphemes.peek().is_none() {
            visual.byte_end
        } else {
            (byte + g.symbol.len()).min(visual.byte_end)
        };
        if byte < hl_end && next_byte > hl_start {
            let start_col = cell;
            let end_col = cell + width.max(1);
            min_col = Some(min_col.map_or(start_col, |prev| prev.min(start_col)));
            max_col = max_col.max(end_col);
        }
        cell += width;
        byte = next_byte;
    }
    let start = min_col?.min(usize::from(max_width));
    let end = max_col.min(usize::from(max_width));
    (start < end).then_some(start as u16..end as u16)
}

#[derive(Default)]
struct CodeCache {
    language: String,
    source: String,
    committed_bytes: usize,
    committed: Vec<Line<'static>>,
    state: Option<(HighlightState, ParseState)>,
    disabled: bool,
    #[cfg(test)]
    highlighted: usize,
}

impl CodeCache {
    fn update(&mut self, language: &str, source: &str) -> Vec<Line<'static>> {
        if self.language != language || !source.starts_with(&self.source) {
            *self = Self::default();
        }
        self.language = language.to_owned();
        self.source = source.to_owned();
        let token = match language {
            "c++" => "cpp",
            "c#" => "cs",
            "shell" | "bash" | "sh" => "sh",
            "javascript" => "js",
            "typescript" => "ts",
            "python" => "py",
            "golang" => "go",
            "yml" => "yaml",
            token => token,
        };
        let syntax = SYNTAXES
            .find_syntax_by_token(token)
            .unwrap_or_else(|| SYNTAXES.find_syntax_plain_text());
        let mut highlighter = if let Some((highlight, parse)) = &self.state {
            HighlightLines::from_state(&THEME, highlight.clone(), parse.clone())
        } else {
            HighlightLines::new(syntax, &THEME)
        };
        let mut tail = None;
        for text in source[self.committed_bytes..].split_inclusive('\n') {
            let mut spans = vec![];
            if text.len() > MAX_HIGHLIGHT_LINE_BYTES {
                self.disabled = true;
            }
            if !self.disabled {
                #[cfg(test)]
                {
                    self.highlighted += 1;
                }
                match highlighter.highlight_line(text, &SYNTAXES) {
                    Ok(ranges) => {
                        for (style, token) in ranges {
                            let mut modifiers = Modifier::empty();
                            if style.font_style.contains(FontStyle::BOLD) {
                                modifiers |= Modifier::BOLD;
                            }
                            if style.font_style.contains(FontStyle::ITALIC) {
                                modifiers |= Modifier::ITALIC;
                            }
                            if style.font_style.contains(FontStyle::UNDERLINE) {
                                modifiers |= Modifier::UNDERLINED;
                            }
                            push_span(
                                &mut spans,
                                &safe(token.trim_end_matches('\n')),
                                Style::default()
                                    .fg(Color::Rgb(
                                        style.foreground.r,
                                        style.foreground.g,
                                        style.foreground.b,
                                    ))
                                    .add_modifier(modifiers),
                            );
                        }
                    }
                    Err(_) => self.disabled = true,
                }
            }
            if self.disabled {
                spans = vec![Span::raw(safe(text.trim_end_matches('\n')))];
            }
            let line = Line::from(spans);
            if text.ends_with('\n') {
                self.committed.push(line);
                self.committed_bytes += text.len();
            } else {
                tail = Some(line);
                break;
            }
            self.state = Some(highlighter.state());
            let (highlight, parse) = self.state.as_ref().unwrap();
            highlighter = HighlightLines::from_state(&THEME, highlight.clone(), parse.clone());
        }
        let mut lines = self.committed.clone();
        if let Some(tail) = tail {
            lines.push(tail);
        }
        lines
    }
}

enum Container {
    Quote,
    List(Option<u64>),
    Item { marker: String, first: bool },
}

#[derive(Default)]
struct Renderer {
    lines: Vec<Line<'static>>,
    current: Vec<Span<'static>>,
    containers: Vec<Container>,
    styles: Vec<Style>,
    continuation: usize,
    continuations: std::collections::BTreeMap<usize, usize>,
    images: std::collections::BTreeMap<usize, ImageSlot>,
}

impl Renderer {
    fn style(&self) -> Style {
        self.styles.last().copied().unwrap_or_default()
    }

    fn prefix(&mut self) -> String {
        let mut prefix = String::new();
        for container in &mut self.containers {
            match container {
                Container::Quote => prefix.push_str("│ "),
                Container::Item { marker, first } => {
                    if *first {
                        prefix.push_str(marker);
                        *first = false;
                    } else {
                        prefix.push_str(&" ".repeat(marker.len()));
                    }
                }
                Container::List(_) => {}
            }
        }
        prefix
    }

    fn text(&mut self, text: &str, style: Style) {
        for (index, text) in safe(text).split('\n').enumerate() {
            if index > 0 {
                self.newline(true);
            }
            if self.current.is_empty() {
                let prefix = self.prefix();
                push_span(
                    &mut self.current,
                    &prefix,
                    Style::default().fg(Color::DarkGray),
                );
            }
            push_span(&mut self.current, text, style);
        }
    }

    fn newline(&mut self, force: bool) {
        if force || !self.current.is_empty() {
            if self.continuation > 0 {
                self.continuations
                    .insert(self.lines.len(), self.continuation);
            }
            self.lines
                .push(Line::from(std::mem::take(&mut self.current)));
        }
    }
}

struct Rendered {
    lines: Vec<Line<'static>>,
    continuations: std::collections::BTreeMap<usize, usize>,
    images: std::collections::BTreeMap<usize, ImageSlot>,
}

fn render(events: &[Event<'static>], code: &mut Vec<CodeCache>) -> Rendered {
    let mut r = Renderer::default();
    let mut code_index = 0;
    let mut index = 0;
    while index < events.len() {
        let event = &events[index];
        index += 1;
        let style = r.style();
        match event {
            Event::Start(Tag::Image { dest_url, .. }) => {
                r.newline(false);
                let mut alt = String::new();
                let mut depth = 1usize;
                while index < events.len() {
                    match &events[index] {
                        Event::Start(Tag::Image { .. }) => depth += 1,
                        Event::End(TagEnd::Image) => {
                            depth -= 1;
                            if depth == 0 {
                                index += 1;
                                break;
                            }
                        }
                        Event::Text(text) | Event::Code(text) => alt.push_str(text),
                        Event::SoftBreak | Event::HardBreak => alt.push(' '),
                        _ => {}
                    }
                    index += 1;
                }
                let prefix = r.prefix();
                let indent = Span::raw(&prefix).width();
                let reference = ImageRef {
                    source: dest_url.to_string(),
                    alt,
                };
                r.current.push(Span::raw(prefix));
                r.text(
                    &format!("[image] {}", reference.alt),
                    style.fg(Color::DarkGray),
                );
                r.images
                    .insert(r.lines.len(), ImageSlot { reference, indent });
                r.newline(true);
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                r.newline(false);
                let language = match kind {
                    CodeBlockKind::Fenced(info) => info
                        .split_whitespace()
                        .next()
                        .unwrap_or_default()
                        .to_ascii_lowercase(),
                    CodeBlockKind::Indented => String::new(),
                };
                let mut source = String::new();
                while index < events.len() {
                    match &events[index] {
                        Event::Text(text) => source.push_str(text),
                        Event::End(TagEnd::CodeBlock) => {
                            index += 1;
                            break;
                        }
                        _ => {}
                    }
                    index += 1;
                }
                if code_index == code.len() {
                    code.push(CodeCache::default());
                }
                if !language.is_empty() {
                    r.text(&language, Style::default().fg(Color::DarkGray));
                    r.newline(false);
                }
                for mut line in code[code_index].update(&language, &source) {
                    let prefix = format!("{}  ", r.prefix());
                    line.spans.insert(0, Span::raw(prefix));
                    r.lines.push(line);
                }
                code_index += 1;
            }
            Event::Start(
                tag @ (Tag::Emphasis
                | Tag::Strong
                | Tag::Strikethrough
                | Tag::Heading { .. }
                | Tag::Link { .. }
                | Tag::TableHead),
            ) => {
                let style = match tag {
                    Tag::Emphasis => style.add_modifier(Modifier::ITALIC),
                    Tag::Strong | Tag::TableHead => style.add_modifier(Modifier::BOLD),
                    Tag::Strikethrough => style.add_modifier(Modifier::CROSSED_OUT),
                    Tag::Heading { level, .. } => {
                        r.newline(false);
                        r.text(
                            &format!("#{} ", *level as u8),
                            Style::default().fg(Color::DarkGray),
                        );
                        r.continuation = r.current.iter().map(Span::width).sum();
                        match *level as u8 {
                            1 | 2 => style.fg(Color::Cyan).add_modifier(Modifier::BOLD),
                            3 => style.add_modifier(Modifier::BOLD),
                            _ => style,
                        }
                    }
                    Tag::Link { .. } => style.fg(Color::Blue).add_modifier(Modifier::UNDERLINED),
                    _ => style,
                };
                r.styles.push(style);
            }
            Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough) => {
                r.styles.pop();
            }
            Event::End(TagEnd::Link) => {
                let mut depth = 1usize;
                for previous in events[..index - 1].iter().rev() {
                    match previous {
                        Event::End(TagEnd::Link) => depth += 1,
                        Event::Start(Tag::Link { dest_url, .. }) => {
                            depth -= 1;
                            if depth == 0 {
                                r.text(&format!(" ({dest_url})"), style);
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                r.styles.pop();
            }
            Event::Start(Tag::BlockQuote(_)) => {
                r.newline(false);
                r.containers.push(Container::Quote);
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                r.newline(false);
                r.containers.pop();
            }
            Event::Start(Tag::List(start)) => {
                r.newline(false);
                r.containers.push(Container::List(*start));
            }
            Event::End(TagEnd::List(_)) => {
                r.newline(false);
                r.containers.pop();
            }
            Event::Start(Tag::Item) => {
                r.newline(false);
                let marker = match r.containers.last_mut() {
                    Some(Container::List(Some(next))) => {
                        let marker = format!("{next}. ");
                        *next = next.saturating_add(1);
                        marker
                    }
                    _ => "- ".to_owned(),
                };
                r.containers.push(Container::Item {
                    marker,
                    first: true,
                });
            }
            Event::End(TagEnd::Item) => {
                r.newline(false);
                r.containers.pop();
            }
            Event::End(TagEnd::Heading(_)) => {
                r.styles.pop();
                r.newline(false);
                r.continuation = 0;
            }
            Event::End(TagEnd::Paragraph | TagEnd::HtmlBlock | TagEnd::TableRow) => {
                r.newline(false)
            }
            Event::End(TagEnd::TableHead) => {
                r.styles.pop();
                r.newline(false);
            }
            Event::Start(Tag::TableCell) => r.text("│ ", style),
            Event::End(TagEnd::TableCell) => r.text(" ", style),
            Event::Text(text) => r.text(text, style),
            Event::Code(text) => r.text(text, style.fg(Color::Cyan)),
            Event::Html(text) | Event::InlineHtml(text) => {
                r.text(text.trim_end_matches('\n'), style.fg(Color::DarkGray))
            }
            Event::SoftBreak => r.text(" ", style),
            Event::HardBreak => r.newline(true),
            Event::Rule => {
                r.newline(false);
                r.text("────────", Style::default().fg(Color::DarkGray));
                r.newline(false);
            }
            Event::TaskListMarker(checked) => r.text(if *checked { "[x] " } else { "[ ] " }, style),
            Event::FootnoteReference(label) => r.text(&format!("[{label}]"), style),
            Event::InlineMath(text) | Event::DisplayMath(text) => r.text(text, style),
            _ => {}
        }
    }
    code.truncate(code_index);
    r.newline(false);
    Rendered {
        lines: r.lines,
        continuations: r.continuations,
        images: r.images,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(document: &mut Document, width: u16) -> Vec<Line<'static>> {
        (0..document.layout(width))
            .map(|row| document.row(row).unwrap().1.clone())
            .collect()
    }

    fn text(document: &mut Document) -> String {
        rows(document, 100)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_markdown_styles_containers_and_literal_html() {
        let mut document = Document::default();
        document.update("# Title\n\n**bold** and *italic* with `code` and ~~removed~~.\n\n> quote\n\n3. first\n4. second\n   - nested\n\n- [x] done\n\n<a>literal</a>\n\n| a | b |\n| - | - |\n| c | d |\n");
        let output = text(&mut document);
        assert!(output.contains("Title"));
        assert!(!output.contains("**"));
        assert!(output.contains("│ quote"));
        assert!(output.contains("3. first\n4. second\n   - nested"));
        assert!(output.contains("- [x] done"));
        assert!(output.contains("<a>literal</a>"));
        assert!(output.contains("│ a │ b"));
        let spans: Vec<_> = document
            .blocks
            .iter()
            .flat_map(|block| &block.lines)
            .flat_map(|line| &line.text.spans)
            .collect();
        assert!(
            spans
                .iter()
                .any(|span| span.content == "bold"
                    && span.style.add_modifier.contains(Modifier::BOLD))
        );
        assert!(
            spans.iter().any(|span| span.content == "italic"
                && span.style.add_modifier.contains(Modifier::ITALIC))
        );
    }

    #[test]
    fn every_stream_prefix_matches_fresh_parsing_and_highlighting() {
        let sources = [
            "Heading\n=======\n\nRead [reference][id].\n\n| name | value |\n| --- | --- |\n| one | two |\n\n- first\n\n  continued\n\n```rust\n/* multi\nline */\nlet text = \"hello\";\n```\n\n[id]: https://example.com\n",
            "> - **nested**\n>\n>   ~~~python\n>   value = \"\"\"multi\n>   line\"\"\"\n>   ~~~\n",
            "```rust\r\nlet crab = \"🦀\\u{4e16}\";\r\n```\r\n\r\n![alt](image.png) and [**link**](https://example.com)",
        ];
        for source in sources {
            let mut incremental = Document::default();
            for end in source
                .char_indices()
                .map(|(index, _)| index)
                .chain([source.len()])
            {
                incremental.update(&source[..end]);
                let mut fresh = Document::default();
                fresh.update(&source[..end]);
                assert_eq!(
                    rows(&mut incremental, 37),
                    rows(&mut fresh, 37),
                    "prefix {end}: {source:?}"
                );
            }
        }
        let mut document = Document::default();
        document.update(sources[0]);
        let output = text(&mut document);
        assert!(output.contains("reference (https://example.com)"));
    }

    #[test]
    fn json_appends_preserve_text_styles_and_incremental_highlighting() {
        let source = "{\n  \"query\": \"🦀\",\n  \"enabled\": true,\n  \"limit\": 2\n}";
        let mut document = Document::default();
        for end in source
            .char_indices()
            .map(|(index, _)| index)
            .chain([source.len()])
        {
            document.json(&source[..end]);
            let mut fresh = Document::default();
            fresh.json(&source[..end]);
            assert_eq!(
                rows(&mut document, 37),
                rows(&mut fresh, 37),
                "prefix {end}: {source:?}"
            );
        }
        assert_eq!(text(&mut document), source);
        let spans: Vec<_> = document
            .blocks
            .iter()
            .flat_map(|block| &block.lines)
            .flat_map(|line| &line.text.spans)
            .collect();
        assert!(
            spans.iter().any(|span| span.content.contains("query")
                && matches!(span.style.fg, Some(Color::Rgb(..))))
        );
        assert!(
            spans.iter().any(|span| span.content.contains("true")
                && matches!(span.style.fg, Some(Color::Rgb(..))))
        );
        let highlighted = |document: &Document| match &document.source {
            Source::Json(cache) => cache.highlighted,
            _ => panic!("expected JSON highlight cache"),
        };
        let before = highlighted(&document);
        document.json(source);
        rows(&mut document, 10);
        assert_eq!(highlighted(&document), before);
        // Growing only the final line reuses all committed lines, even after resize.
        document.json(&format!("{source}\n"));
        assert_eq!(highlighted(&document), before + 1);
        assert_eq!(text(&mut document), format!("{source}\n"));

        let malformed = "{\"value\": \"**literal** ![inert](image.png) \u{1b}";
        document.json(malformed);
        assert_eq!(text(&mut document), safe(malformed));
        assert!(document.image(Position::default()).is_none());
        document.update(malformed);
        assert!(matches!(document.source, Source::Markdown(_)));
        document.literal(malformed, Style::default());
        assert_eq!(text(&mut document), safe(malformed));
    }

    #[test]
    fn streaming_code_blocks_only_highlight_new_or_incomplete_lines() {
        let mut document = Document::default();
        document.update("```rust\n/* start\n");
        let first = document.blocks[0].code[0].highlighted;
        document.update("```rust\n/* start\ncomment");
        assert_eq!(document.blocks[0].code[0].highlighted, first + 1);
        document.update("```rust\n/* start\ncomment */\nlet value = 42;\n");
        assert_eq!(document.blocks[0].code[0].highlighted, first + 3);
    }

    #[test]
    fn idle_and_resize_reuse_parsing_and_code_highlights() {
        let source = "Unchanged paragraph.\n\n```rust\nlet value = 42;\n```\n\nTail";
        let mut document = Document::default();
        document.update(source);
        rows(&mut document, 40);
        let cached = document.blocks[0].lines[0].rows.as_ptr();
        let highlighted = document.blocks[1].code[0].highlighted;
        document.update(source);
        rows(&mut document, 40);
        assert_eq!(document.parses, 1);
        assert_eq!(document.blocks[0].lines[0].rows.as_ptr(), cached);
        document.update(&format!("{source} appended"));
        rows(&mut document, 40);
        assert_eq!(document.blocks[0].lines[0].rows.as_ptr(), cached);
        rows(&mut document, 15);
        assert_eq!(document.parses, 2);
        assert_eq!(document.blocks[1].code[0].highlighted, highlighted);
    }

    #[test]
    fn code_appends_preserve_complete_lines_and_rollback_partial_lines() {
        let mut code = CodeCache::default();
        code.update("rust", "/* open\n");
        let committed = code.highlighted;
        code.update("rust", "/* open\ncomment");
        assert_eq!(code.highlighted, committed + 1);
        let result = code.update("rust", "/* open\ncomment */\nlet value = 1;\n");
        assert_eq!(code.highlighted, committed + 3);
        assert_eq!(
            result,
            CodeCache::default().update("rust", "/* open\ncomment */\nlet value = 1;\n")
        );
        let changed = code.update("python", "print(42)\n");
        assert_eq!(
            changed,
            CodeCache::default().update("python", "print(42)\n")
        );
        assert!(
            changed
                .iter()
                .flat_map(|line| &line.spans)
                .any(|span| matches!(span.style.fg, Some(Color::Rgb(..))))
        );
    }

    #[test]
    fn code_fallback_preserves_text_and_does_not_reuse_invalid_state() {
        let mut code = CodeCache::default();
        let source = format!(
            "{}\nlet value = 42;\n",
            "x".repeat(MAX_HIGHLIGHT_LINE_BYTES + 1)
        );
        let lines = code.update("rust", &source);
        assert!(code.disabled);
        assert_eq!(
            lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
            source.trim_end_matches('\n')
        );
        assert!(
            lines[1]
                .spans
                .iter()
                .all(|span| span.style == Style::default())
        );
        let unknown = code.update("unknown-language", "plain\n");
        assert_eq!(unknown[0].to_string(), "plain");
    }

    #[test]
    fn unicode_wrapping_preserves_styles_text_and_anchor_positions() {
        let line = Line::from(vec![
            Span::styled("Hello ", Style::default().fg(Color::Cyan)),
            Span::raw("\u{4e16}\u{754c} 👩‍💻 e\u{301} end"),
        ]);
        for width in [1, 2, 7, 12, 100] {
            let wrapped = wrap(&line, width, 0);
            assert!(wrapped.iter().all(|row| row.line.width() <= width as usize));
            if width >= 2 {
                assert_eq!(
                    wrapped
                        .iter()
                        .map(|row| row.line.to_string())
                        .collect::<String>(),
                    line.to_string()
                );
            }
        }
        let mut document = Document::default();
        document.update("Hello world with several words and more text");
        document.layout(10);
        let position = document.row(2).unwrap().0;
        document.layout(7);
        let located = document.locate(position);
        assert!(document.row(located).unwrap().0.byte <= position.byte);
        assert_eq!(document.layout(0), 0);
    }

    #[test]
    fn layout_anchors_round_trip_including_block_gaps() {
        let mut document = Document::default();
        document.update("First block\n\nSecond block with wrapping\n\n- one\n- two");
        let height = document.layout(12);
        for row in 0..height {
            assert_eq!(document.locate(document.row(row).unwrap().0), row);
        }
    }

    #[test]
    fn headings_show_all_six_levels_and_align_wrapped_continuations() {
        let mut document = Document::default();
        document.update("# First\n\n## Second\n\n### Third\n\n#### Fourth\n\n##### Fifth\n\n###### Sixth\n\nSetext\n======\n\nSubtitle\n--------");
        let output = text(&mut document);
        for expected in [
            "#1 First",
            "#2 Second",
            "#3 Third",
            "#4 Fourth",
            "#5 Fifth",
            "#6 Sixth",
            "#1 Setext",
            "#2 Subtitle",
        ] {
            assert!(output.contains(expected), "{output}");
        }
        document.update("### A longer heading that wraps");
        let wrapped = rows(&mut document, 12);
        assert_eq!(wrapped[0].to_string(), "#3 A longer ");
        assert!(
            wrapped
                .iter()
                .skip(1)
                .all(|line| line.to_string().starts_with("   "))
        );
        for width in [0, 1, 2, 3] {
            rows(&mut document, width);
        }
    }

    #[test]
    fn terminal_controls_are_escaped_after_markdown_parsing() {
        let mut document = Document::default();
        document.update("# Hello\n\n```text\n\u{1b}[2J\tvalue\n```\n\n[link](https://example.com)");
        let output = text(&mut document);
        assert!(!output.contains('\u{1b}'));
        assert!(output.contains("\\u{1b}[2J    value"));
        assert!(output.contains("link (https://example.com)"));
    }

    #[test]
    fn logical_lines_and_visual_row_selection_helpers_handle_gaps_indents_and_empty_rows() {
        let mut document = Document::default();
        document.update("### A longer heading that wraps\n\nsecond block");
        let _ = document.layout(12);
        let logical = document.logical_lines();
        // Multi-block document includes the blank inter-block gap line.
        assert!(
            logical
                .iter()
                .any(|(pos, text)| !pos.is_content && text.is_empty())
        );
        assert!(logical.iter().any(|(_, text)| text == "second block"));

        // Row 1 is the wrapped continuation line of the heading (with continuation indent > 0).
        let (_, _, cont) = document.row_details(1).unwrap();
        assert!(cont.indent > 0);
        // Column inside indent snaps to start of continuation row; column past end snaps to byte_end.
        assert_eq!(visual_row_point(cont, 0), (cont.byte, cont.byte));
        assert_eq!(visual_row_point(cont, 99), (cont.byte_end, cont.byte_end));
        // Highlighting inside continuation row skips indent cells and handles empty/no-overlap ranges.
        assert_eq!(visual_row_highlight_cols(cont, 0..0, 12), None);
        assert_eq!(visual_row_highlight_cols(cont, 0..cont.byte, 12), None);
        let cols = visual_row_highlight_cols(cont, cont.byte..cont.byte_end, 12).unwrap();
        assert!(cols.start >= cont.indent as u16);

        // Empty visual row returns (0, 0) and None highlight.
        let empty = VisualRow {
            byte: 0,
            byte_end: 0,
            indent: 0,
            line: Line::default(),
        };
        assert_eq!(visual_row_point(&empty, 3), (0, 0));
        assert_eq!(visual_row_highlight_cols(&empty, 0..5, 12), None);
    }
}
