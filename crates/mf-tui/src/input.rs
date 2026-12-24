//! Terminal event batching and mouse debouncing shared by TUI event loops.

use crossterm::event::{self, Event, KeyEventKind, MouseButton, MouseEventKind};
use std::{
    io,
    time::{Duration, Instant},
};

const DEFAULT_SCROLL_DEBOUNCE: Duration = Duration::from_millis(20);
const MAX_DRAIN_EVENTS: usize = 1024;
const MAX_DRAIN_TIME: Duration = Duration::from_millis(8);

#[derive(Clone, Copy, Debug)]
struct ScrollThrottle {
    kind: MouseEventKind,
    last_emitted: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DrainAction {
    Continue,
    Stop,
}

/// Drains immediately available terminal events in bounded batches while dropping inert mouse
/// events, coalescing consecutive resizes, and throttling high-frequency mouse wheel bursts so
/// keyboard control and signals are never blocked behind a mouse backlog.
#[derive(Debug)]
pub struct InputBatcher {
    scroll: Option<ScrollThrottle>,
    debounce: Duration,
    max_drain_events: usize,
    max_drain_time: Duration,
}

impl Default for InputBatcher {
    fn default() -> Self {
        Self::new(DEFAULT_SCROLL_DEBOUNCE)
    }
}

impl InputBatcher {
    pub fn new(debounce: Duration) -> Self {
        Self {
            scroll: None,
            debounce,
            max_drain_events: MAX_DRAIN_EVENTS,
            max_drain_time: MAX_DRAIN_TIME,
        }
    }

    pub fn poll_batch(
        &mut self,
        timeout: Duration,
        should_wake: impl FnMut() -> bool,
        out: &mut Vec<Event>,
    ) -> io::Result<()> {
        self.poll_batch_from(
            timeout,
            Instant::now,
            event::poll,
            event::read,
            should_wake,
            out,
        )
    }

    pub fn poll_batch_from<E>(
        &mut self,
        timeout: Duration,
        mut now: impl FnMut() -> Instant,
        mut poll: impl FnMut(Duration) -> Result<bool, E>,
        mut read: impl FnMut() -> Result<Event, E>,
        mut should_wake: impl FnMut() -> bool,
        out: &mut Vec<Event>,
    ) -> Result<(), E> {
        out.clear();
        let deadline = now() + timeout;
        loop {
            if should_wake() {
                return Ok(());
            }
            let current = now();
            let remaining = deadline.saturating_duration_since(current);
            if !poll(remaining)? {
                return Ok(());
            }
            let drain_started = now();
            let mut drained = 0usize;
            loop {
                let event = read()?;
                let timestamp = now();
                let action = self.accept_event(event, timestamp, out);
                drained += 1;
                if action == DrainAction::Stop
                    || drained >= self.max_drain_events
                    || timestamp.saturating_duration_since(drain_started) >= self.max_drain_time
                {
                    return Ok(());
                }
                if !poll(Duration::ZERO)? {
                    break;
                }
            }
            if !out.is_empty() || now() >= deadline {
                return Ok(());
            }
        }
    }

    #[cfg(test)]
    pub fn accept(&mut self, event: Event, now: Instant, out: &mut Vec<Event>) {
        let _ = self.accept_event(event, now, out);
    }

    fn accept_event(&mut self, event: Event, now: Instant, out: &mut Vec<Event>) -> DrainAction {
        match event {
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                self.scroll = None;
                out.push(Event::Key(key));
                DrainAction::Stop
            }
            Event::Paste(text) => {
                self.scroll = None;
                out.push(Event::Paste(text));
                DrainAction::Stop
            }
            Event::Resize(width, height) => {
                self.scroll = None;
                if let Some(Event::Resize(prev_w, prev_h)) = out.last_mut() {
                    *prev_w = width;
                    *prev_h = height;
                } else {
                    out.push(Event::Resize(width, height));
                }
                DrainAction::Continue
            }
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::Down(MouseButton::Left)
                | MouseEventKind::Down(MouseButton::Right)
                | MouseEventKind::Up(MouseButton::Left) => {
                    self.scroll = None;
                    out.push(Event::Mouse(mouse));
                    DrainAction::Stop
                }
                MouseEventKind::Drag(MouseButton::Left) => {
                    self.scroll = None;
                    if let Some(Event::Mouse(prev)) = out.last_mut()
                        && prev.kind == MouseEventKind::Drag(MouseButton::Left)
                    {
                        *prev = mouse;
                    } else {
                        out.push(Event::Mouse(mouse));
                    }
                    DrainAction::Continue
                }
                MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
                | MouseEventKind::ScrollLeft
                | MouseEventKind::ScrollRight => {
                    if let Some(prev) = self.scroll
                        && prev.kind == mouse.kind
                        && now.saturating_duration_since(prev.last_emitted) < self.debounce
                    {
                        return DrainAction::Continue;
                    }
                    self.scroll = Some(ScrollThrottle {
                        kind: mouse.kind,
                        last_emitted: now,
                    });
                    out.push(Event::Mouse(mouse));
                    DrainAction::Continue
                }
                // Inert mouse motion and middle/non-left releases never update TUI state
                // and must not reset active scroll throttling.
                _ => DrainAction::Continue,
            },
            _ => DrainAction::Continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};
    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
    };

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    #[test]
    fn drains_mouse_backlog_debounces_scrolls_and_delivers_trailing_keys_immediately() {
        let mut batcher = InputBatcher::default();
        let base = Instant::now();
        let queue = RefCell::new(VecDeque::new());
        for i in 0..200 {
            let mut q = queue.borrow_mut();
            q.push_back(mouse(MouseEventKind::Moved, i as u16, 1));
            q.push_back(mouse(MouseEventKind::ScrollDown, 10, 5));
            q.push_back(mouse(MouseEventKind::Drag(MouseButton::Right), 10, 5));
            q.push_back(mouse(MouseEventKind::Up(MouseButton::Right), 10, 5));
        }
        queue
            .borrow_mut()
            .push_back(key(KeyCode::Char('c'), KeyModifiers::CONTROL));

        let mut out = Vec::new();
        batcher
            .poll_batch_from(
                Duration::from_millis(50),
                || base,
                |_| Ok::<bool, io::Error>(!queue.borrow().is_empty()),
                || Ok(queue.borrow_mut().pop_front().expect("queued event")),
                || false,
                &mut out,
            )
            .unwrap();

        assert!(queue.borrow().is_empty());
        assert_eq!(
            out,
            vec![
                mouse(MouseEventKind::ScrollDown, 10, 5),
                key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            ]
        );
    }

    #[test]
    fn coalesces_left_drags_and_forwards_left_release_and_right_click() {
        let mut batcher = InputBatcher::default();
        let base = Instant::now();
        let mut out = Vec::new();

        batcher.accept(
            mouse(MouseEventKind::Drag(MouseButton::Left), 2, 1),
            base,
            &mut out,
        );
        batcher.accept(
            mouse(MouseEventKind::Drag(MouseButton::Left), 5, 1),
            base,
            &mut out,
        );
        batcher.accept(
            mouse(MouseEventKind::Drag(MouseButton::Left), 9, 2),
            base,
            &mut out,
        );
        assert_eq!(
            out,
            vec![mouse(MouseEventKind::Drag(MouseButton::Left), 9, 2)]
        );

        batcher.accept(
            mouse(MouseEventKind::Up(MouseButton::Left), 9, 2),
            base,
            &mut out,
        );
        batcher.accept(
            mouse(MouseEventKind::Down(MouseButton::Right), 9, 2),
            base,
            &mut out,
        );
        assert_eq!(
            out,
            vec![
                mouse(MouseEventKind::Drag(MouseButton::Left), 9, 2),
                mouse(MouseEventKind::Up(MouseButton::Left), 9, 2),
                mouse(MouseEventKind::Down(MouseButton::Right), 9, 2),
            ]
        );
    }

    #[test]
    fn leading_edge_scroll_throttle_allows_periodic_ticks_reversals_and_clicks() {
        let mut batcher = InputBatcher::new(Duration::from_millis(20));
        let base = Instant::now();
        let mut out = Vec::new();

        // First tick emits immediately; ticks within 20ms are suppressed even with Moved in between.
        batcher.accept(mouse(MouseEventKind::ScrollDown, 1, 1), base, &mut out);
        batcher.accept(
            mouse(MouseEventKind::Moved, 2, 2),
            base + Duration::from_millis(5),
            &mut out,
        );
        batcher.accept(
            mouse(MouseEventKind::ScrollDown, 2, 2),
            base + Duration::from_millis(10),
            &mut out,
        );
        batcher.accept(
            mouse(MouseEventKind::ScrollDown, 2, 2),
            base + Duration::from_millis(19),
            &mut out,
        );
        assert_eq!(out.len(), 1);

        // At 20ms, the next tick in the same direction is emitted.
        batcher.accept(
            mouse(MouseEventKind::ScrollDown, 2, 2),
            base + Duration::from_millis(20),
            &mut out,
        );
        assert_eq!(out.len(), 2);

        // Direction reversal is never delayed by the previous direction's window.
        batcher.accept(
            mouse(MouseEventKind::ScrollUp, 2, 2),
            base + Duration::from_millis(21),
            &mut out,
        );
        assert_eq!(out.len(), 3);

        // Left click emits immediately and resets the scroll throttle.
        batcher.accept(
            mouse(MouseEventKind::Down(MouseButton::Left), 3, 4),
            base + Duration::from_millis(22),
            &mut out,
        );
        batcher.accept(
            mouse(MouseEventKind::ScrollUp, 3, 4),
            base + Duration::from_millis(23),
            &mut out,
        );
        assert_eq!(out.len(), 5);

        // Consecutive resizes coalesce, paste passes through, and key release/focus are dropped.
        batcher.accept(
            Event::Resize(80, 24),
            base + Duration::from_millis(24),
            &mut out,
        );
        batcher.accept(
            Event::Resize(100, 30),
            base + Duration::from_millis(25),
            &mut out,
        );
        batcher.accept(
            Event::Paste("hello".into()),
            base + Duration::from_millis(26),
            &mut out,
        );
        let mut release = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        batcher.accept(
            Event::Key(release),
            base + Duration::from_millis(27),
            &mut out,
        );
        batcher.accept(
            Event::FocusGained,
            base + Duration::from_millis(28),
            &mut out,
        );
        assert_eq!(out[5], Event::Resize(100, 30));
        assert_eq!(out[6], Event::Paste("hello".into()));
        assert_eq!(out.len(), 7);
    }

    #[test]
    fn inert_mouse_events_keep_waiting_until_deadline_or_wake_and_respect_drain_budget() {
        let mut batcher = InputBatcher::default();
        let base = Instant::now();
        let now = Cell::new(base);
        let mut polls = 0usize;
        let mut out = Vec::new();

        // Inert motion at t=5ms does not cause an immediate empty return; it waits for remaining time.
        batcher
            .poll_batch_from(
                Duration::from_millis(50),
                || now.get(),
                |wait| {
                    polls += 1;
                    if polls == 1 {
                        assert_eq!(wait, Duration::from_millis(50));
                        now.set(now.get() + Duration::from_millis(5));
                        Ok::<bool, io::Error>(true)
                    } else if polls == 2 {
                        assert_eq!(wait, Duration::ZERO);
                        Ok(false)
                    } else {
                        assert_eq!(wait, Duration::from_millis(45));
                        now.set(now.get() + wait);
                        Ok(false)
                    }
                },
                || Ok(mouse(MouseEventKind::Moved, 0, 0)),
                || false,
                &mut out,
            )
            .unwrap();
        assert!(out.is_empty());
        assert_eq!(polls, 3);

        // Early wake (e.g. SIGINT) exits poll_batch_from immediately without blocking.
        let mut wake_polls = 0usize;
        batcher
            .poll_batch_from(
                Duration::from_millis(50),
                || base,
                |_| {
                    wake_polls += 1;
                    Ok::<bool, io::Error>(false)
                },
                || unreachable!(),
                || true,
                &mut out,
            )
            .unwrap();
        assert_eq!(wake_polls, 0);

        // Continuous flood hits max_drain_events and yields back to the TUI loop cleanly.
        batcher.max_drain_events = 4;
        let mut reads = 0usize;
        batcher
            .poll_batch_from(
                Duration::from_millis(50),
                || base,
                |_| Ok::<bool, io::Error>(true),
                || {
                    reads += 1;
                    Ok(mouse(MouseEventKind::Moved, reads as u16, 0))
                },
                || false,
                &mut out,
            )
            .unwrap();
        assert_eq!(reads, 4);
        assert!(out.is_empty());
    }

    #[test]
    fn discrete_control_events_stop_drain_so_mode_transitions_redraw_before_next_key() {
        let mut batcher = InputBatcher::default();
        let base = Instant::now();
        let queue = RefCell::new(VecDeque::from([
            mouse(MouseEventKind::Moved, 1, 1),
            key(KeyCode::Char('p'), KeyModifiers::CONTROL),
            key(KeyCode::Down, KeyModifiers::NONE),
            key(KeyCode::Enter, KeyModifiers::NONE),
        ]));

        let mut out = Vec::new();
        batcher
            .poll_batch_from(
                Duration::from_millis(50),
                || base,
                |_| Ok::<bool, io::Error>(!queue.borrow().is_empty()),
                || Ok(queue.borrow_mut().pop_front().expect("queued event")),
                || false,
                &mut out,
            )
            .unwrap();
        assert_eq!(out, vec![key(KeyCode::Char('p'), KeyModifiers::CONTROL)]);
        assert_eq!(queue.borrow().len(), 2);

        batcher
            .poll_batch_from(
                Duration::from_millis(50),
                || base,
                |_| Ok::<bool, io::Error>(!queue.borrow().is_empty()),
                || Ok(queue.borrow_mut().pop_front().expect("queued event")),
                || false,
                &mut out,
            )
            .unwrap();
        assert_eq!(out, vec![key(KeyCode::Down, KeyModifiers::NONE)]);
        assert_eq!(queue.borrow().len(), 1);
    }
}
