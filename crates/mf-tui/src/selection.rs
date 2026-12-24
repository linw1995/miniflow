//! Viewport-level cell text selection and clipboard helpers shared across TUI surfaces.

use crate::clipboard::Clipboard;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::{Position, Rect},
    style::{Modifier, Style},
    text::Span,
};

pub fn format_copied_notice(label: &str, text: &str) -> String {
    let chars = text.chars().count();
    let unit = if chars == 1 { "char" } else { "chars" };
    format!("Copied {label} ({chars} {unit})")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionMouseOutcome {
    /// Event does not belong to text selection; let the view handle it normally.
    Pass,
    /// Left button press initialized a potential drag; caller may still handle clicks.
    Started,
    /// Selection changed (updated during drag or cleared on release); caller should redraw.
    Updated,
    /// User right-clicked while a selection is active and requested copying it.
    CopyRequested,
}

/// Screen-buffer text selection for TUI views without a logical document model
/// (workflow graph inspector, details, traces/logs, and remote dashboards).
#[derive(Debug, Default)]
pub struct ViewportSelection {
    anchor: Option<Position>,
    head: Option<Position>,
    dragging: bool,
    dragged: bool,
    buffer: Option<Buffer>,
}

impl ViewportSelection {
    pub fn has_selection(&self) -> bool {
        self.dragged && self.anchor.is_some() && self.head.is_some()
    }

    pub fn clear(&mut self) {
        self.anchor = None;
        self.head = None;
        self.dragging = false;
        self.dragged = false;
    }

    fn clamp(&self, pos: Position) -> Option<Position> {
        let area = self.buffer.as_ref()?.area;
        if area.is_empty() {
            return None;
        }
        Some(Position::new(
            pos.x.clamp(area.x, area.right().saturating_sub(1)),
            pos.y.clamp(area.y, area.bottom().saturating_sub(1)),
        ))
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> SelectionMouseOutcome {
        let pos = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(buf) = &self.buffer
                    && !buf.area.contains(pos)
                {
                    let had = self.has_selection();
                    self.clear();
                    return if had {
                        SelectionMouseOutcome::Updated
                    } else {
                        SelectionMouseOutcome::Pass
                    };
                }
                self.anchor = Some(pos);
                self.head = Some(pos);
                self.dragging = true;
                self.dragged = false;
                SelectionMouseOutcome::Started
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if !self.dragging {
                    return SelectionMouseOutcome::Pass;
                }
                let clamped = self.clamp(pos).unwrap_or(pos);
                self.head = Some(clamped);
                if self.anchor != self.head {
                    self.dragged = true;
                }
                SelectionMouseOutcome::Updated
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if !self.dragging {
                    return SelectionMouseOutcome::Pass;
                }
                self.dragging = false;
                if !self.dragged {
                    self.anchor = None;
                    self.head = None;
                }
                SelectionMouseOutcome::Updated
            }
            MouseEventKind::Down(MouseButton::Right) => {
                if self.has_selection() {
                    SelectionMouseOutcome::CopyRequested
                } else {
                    SelectionMouseOutcome::Pass
                }
            }
            _ => SelectionMouseOutcome::Pass,
        }
    }

    fn normalized_range(&self, area: Rect) -> Option<(Position, Position)> {
        if !self.has_selection() || area.is_empty() {
            return None;
        }
        let max_x = area.right().saturating_sub(1);
        let max_y = area.bottom().saturating_sub(1);
        let clamp = |p: Position| Position::new(p.x.clamp(area.x, max_x), p.y.clamp(area.y, max_y));
        let a = clamp(self.anchor?);
        let b = clamp(self.head?);
        if (a.y, a.x) <= (b.y, b.x) {
            Some((a, b))
        } else {
            Some((b, a))
        }
    }

    /// Snapshot the rendered frame before applying selection styling, then highlight
    /// any active selection directly in the frame buffer.
    pub fn capture_and_highlight(&mut self, frame: &mut Frame<'_>) {
        let area = frame.area();
        if self.buffer.as_ref().is_some_and(|buf| buf.area != area) {
            self.clear();
        }
        let buf = frame.buffer_mut();
        self.buffer = Some(buf.clone());

        let Some((start, end)) = self.normalized_range(area) else {
            return;
        };
        for y in start.y..=end.y {
            let mut x_start = if y == start.y { start.x } else { area.x };
            let mut x_end = if y == end.y {
                end.x
            } else {
                area.right().saturating_sub(1)
            };
            if x_start > area.x
                && let Some(prev) = buf.cell((x_start - 1, y))
                && Span::raw(prev.symbol()).width() > 1
            {
                x_start -= 1;
            }
            if x_end + 1 < area.right()
                && let Some(last) = buf.cell((x_end, y))
                && Span::raw(last.symbol()).width() > 1
            {
                x_end += 1;
            }
            for x in x_start..=x_end {
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_style(Style::default().add_modifier(Modifier::REVERSED));
                }
            }
        }
    }

    pub fn extract_text(&self) -> Option<String> {
        let buf = self.buffer.as_ref()?;
        let area = buf.area;
        let (start, end) = self.normalized_range(area)?;
        let mut lines = Vec::with_capacity(usize::from(end.y - start.y) + 1);
        for y in start.y..=end.y {
            let mut x = if y == start.y { start.x } else { area.x };
            let x_end = if y == end.y {
                end.x
            } else {
                area.right().saturating_sub(1)
            };
            if x > area.x
                && let Some(prev) = buf.cell((x - 1, y))
                && Span::raw(prev.symbol()).width() > 1
            {
                x -= 1;
            }
            let mut line = String::new();
            while x <= x_end {
                let Some(cell) = buf.cell((x, y)) else {
                    break;
                };
                let sym = cell.symbol();
                let width = Span::raw(sym).width();
                if !sym.is_empty() {
                    line.push_str(sym);
                }
                x = x.saturating_add(width.max(1) as u16);
            }
            lines.push(line.trim_end_matches(' ').to_owned());
        }
        let joined = lines.join("\n");
        if joined.is_empty() {
            None
        } else {
            Some(joined)
        }
    }

    /// Copy the active selection to `clipboard`, returning a user-facing status notice.
    pub fn copy_to(&self, clipboard: &mut dyn Clipboard) -> Option<String> {
        let text = self.extract_text()?;
        Some(match clipboard.copy(&text) {
            Ok(()) => format_copied_notice("selection", &text),
            Err(error) => format!("Could not copy selection: {error}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::ClipboardError;
    use crossterm::event::KeyModifiers;
    use ratatui::{Terminal, backend::TestBackend, widgets::Paragraph};

    struct VecClipboard {
        copied: Vec<String>,
        fail: bool,
    }

    impl Clipboard for VecClipboard {
        fn copy(&mut self, text: &str) -> Result<(), ClipboardError> {
            if self.fail {
                return Err(ClipboardError::Unavailable);
            }
            self.copied.push(text.to_owned());
            Ok(())
        }
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn viewport_selection_extracts_single_multi_line_reverse_and_wide_chars() {
        let mut terminal = Terminal::new(TestBackend::new(20, 4)).unwrap();
        let mut sel = ViewportSelection::default();
        terminal
            .draw(|frame| {
                frame.render_widget(
                    Paragraph::new("hello world\na你好b\nline three"),
                    frame.area(),
                );
                sel.capture_and_highlight(frame);
            })
            .unwrap();

        // Simple click without drag does not create a selection.
        assert_eq!(
            sel.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 1, 0)),
            SelectionMouseOutcome::Started
        );
        assert_eq!(
            sel.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 1, 0)),
            SelectionMouseOutcome::Updated
        );
        assert!(!sel.has_selection());
        assert_eq!(sel.extract_text(), None);

        // Single-line forward drag: "world" (cols 6..=10 on row 0).
        sel.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 6, 0));
        sel.handle_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 10, 0));
        sel.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 10, 0));
        assert!(sel.has_selection());
        assert_eq!(sel.extract_text().as_deref(), Some("world"));

        // Right-click requests copy and writes via clipboard.
        assert_eq!(
            sel.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Right), 8, 0)),
            SelectionMouseOutcome::CopyRequested
        );
        let mut clip = VecClipboard {
            copied: Vec::new(),
            fail: false,
        };
        let notice = sel.copy_to(&mut clip).unwrap();
        assert_eq!(clip.copied, vec!["world"]);
        assert_eq!(notice, "Copied selection (5 chars)");

        // Reverse multi-line drag across wide CJK glyphs (from row 1 col 3 back to row 0 col 6).
        // Row 1: 'a'(0), '你'(1..2), '好'(3..4), 'b'(5).
        sel.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 3, 1));
        sel.handle_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 6, 0));
        sel.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 6, 0));
        assert_eq!(sel.extract_text().as_deref(), Some("world\na你好"));

        // Highlighting marks selected cells with REVERSED without corrupting subsequent extracts.
        terminal
            .draw(|frame| {
                frame.render_widget(
                    Paragraph::new("hello world\na你好b\nline three"),
                    frame.area(),
                );
                sel.capture_and_highlight(frame);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        assert!(buf[(6, 0)].modifier.contains(Modifier::REVERSED));
        assert!(!buf[(5, 0)].modifier.contains(Modifier::REVERSED));
        assert!(buf[(1, 1)].modifier.contains(Modifier::REVERSED));
        assert!(buf[(3, 1)].modifier.contains(Modifier::REVERSED));
        assert!(!buf[(5, 1)].modifier.contains(Modifier::REVERSED));

        // Clipboard error surfaces cleanly.
        clip.fail = true;
        let err_notice = sel.copy_to(&mut clip).unwrap();
        assert!(err_notice.contains("Could not copy selection"));

        // Terminal resize clears active selection.
        let mut resized = Terminal::new(TestBackend::new(30, 5)).unwrap();
        resized
            .draw(|frame| {
                sel.capture_and_highlight(frame);
            })
            .unwrap();
        assert!(!sel.has_selection());

        // Drag/up/right-click without active selection or drag return Pass.
        assert_eq!(
            sel.handle_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 2, 0)),
            SelectionMouseOutcome::Pass
        );
        assert_eq!(
            sel.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 2, 0)),
            SelectionMouseOutcome::Pass
        );
        assert_eq!(
            sel.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Right), 2, 0)),
            SelectionMouseOutcome::Pass
        );

        // Wide-character start snapping: dragging from trailing half of '你' (col 2) to col 3.
        terminal
            .draw(|frame| {
                frame.render_widget(Paragraph::new("a你好b\n     "), frame.area());
                sel.capture_and_highlight(frame);
            })
            .unwrap();
        sel.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 2, 0));
        sel.handle_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 3, 0));
        sel.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 3, 0));
        assert_eq!(sel.extract_text().as_deref(), Some("你好"));
        terminal
            .draw(|frame| {
                frame.render_widget(Paragraph::new("a你好b\n     "), frame.area());
                sel.capture_and_highlight(frame);
            })
            .unwrap();
        assert!(
            terminal.backend().buffer()[(1, 0)]
                .modifier
                .contains(Modifier::REVERSED)
        );

        // Clicking outside buffer area clears active selection (Updated) and passes when already empty.
        assert_eq!(
            sel.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 99, 99)),
            SelectionMouseOutcome::Updated
        );
        assert!(!sel.has_selection());
        assert_eq!(
            sel.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 99, 99)),
            SelectionMouseOutcome::Pass
        );

        // Selecting only whitespace yields None.
        sel.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 0, 1));
        sel.handle_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 4, 1));
        sel.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 4, 1));
        assert_eq!(sel.extract_text(), None);

        // Empty buffer area handles clamp safely.
        let mut empty = Terminal::new(TestBackend::new(0, 0)).unwrap();
        empty
            .draw(|frame| {
                sel.capture_and_highlight(frame);
            })
            .unwrap();
        assert_eq!(sel.clamp(Position::new(0, 0)), None);
    }
}
