use super::{ChatRunError, IoSnafu, WorkerPanicSnafu};
use mf_chat::{ChatDatabase, ChatError, display::Page};
use snafu::{OptionExt, ResultExt};
use std::{
    ops::Range,
    sync::Arc,
    thread::{self, JoinHandle},
};

struct Pending {
    range: Range<i64>,
    stale: bool,
    reader: JoinHandle<Result<Page, ChatError>>,
}

/// Only visited sequence intervals have headers. Neighbours are joined so a tool call and
/// its result, or a turn and its usage, can meet across a fetch boundary.
#[derive(Default)]
pub struct History {
    pages: Vec<Page>,
    pending: Option<Pending>,
    failed: Option<Range<i64>>,
}

impl History {
    pub fn pages(&self) -> &[Page] {
        &self.pages
    }

    pub fn clear(&mut self) {
        self.pages.clear();
        self.failed = None;
        // Keep at most one reader, even when sessions are switched faster than SQLite responds.
        if let Some(pending) = &mut self.pending {
            pending.stale = true;
        }
    }

    pub fn insert(&mut self, mut page: Page) {
        let first = self
            .pages
            .partition_point(|p| p.range.end < page.range.start);
        let end = self
            .pages
            .partition_point(|p| p.range.start <= page.range.end);
        let mut joined = self.pages.drain(first..end);
        if let Some(mut old) = joined.next() {
            for next in joined.by_ref() {
                old.range.end = next.range.end;
                old.messages.extend(next.messages);
            }
            let start = old
                .messages
                .partition_point(|m| m.sequence < page.range.start);
            let end = old
                .messages
                .partition_point(|m| m.sequence < page.range.end);
            old.messages.splice(start..end, page.messages);
            old.range.start = old.range.start.min(page.range.start);
            old.range.end = old.range.end.max(page.range.end);
            page = old;
        }
        drop(joined);
        self.pages.insert(first, page);
    }

    fn missing(&self, range: &Range<i64>) -> bool {
        !self
            .pages
            .iter()
            .any(|p| p.range.start < range.end && range.start < p.range.end)
    }

    pub fn retry_on_scroll(&mut self) {
        self.failed = None;
    }

    pub fn request(
        &mut self,
        db: &Arc<ChatDatabase>,
        session: &str,
        range: Range<i64>,
    ) -> Result<(), ChatRunError> {
        if range.is_empty()
            || self.pending.is_some()
            || self.failed.as_ref() == Some(&range)
            || !self.missing(&range)
        {
            return Ok(());
        }
        let database = Arc::clone(db);
        let session = session.to_owned();
        let window = range.clone();
        // The turn worker can be inside a running command while the reader scrolls.
        let read = thread::Builder::new()
            .name("mf-chat-history".into())
            .spawn(move || database.display_range(&session, window));
        match read {
            Ok(reader) => {
                self.pending = Some(Pending {
                    range,
                    stale: false,
                    reader,
                })
            }
            Err(error) => {
                self.failed = Some(range);
                return Err(error).context(IoSnafu {
                    operation: "start chat history reader",
                });
            }
        }
        Ok(())
    }

    pub fn poll(&mut self) -> Result<(), ChatRunError> {
        let Some(read) = self.pending.take_if(|p| p.reader.is_finished()) else {
            return Ok(());
        };
        let result = read.reader.join();
        // A tail refresh may have already supplied newer facts for this interval.
        if !read.stale && self.missing(&read.range) {
            self.failed = Some(read.range);
            self.insert(result.ok().context(WorkerPanicSnafu)??);
            self.failed = None;
        }
        Ok(())
    }
}

impl Drop for History {
    fn drop(&mut self) {
        if let Some(read) = self.pending.take() {
            let _ = read.reader.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mf_chat::{ConversationResult, ModelIdentity};
    use std::time::{Duration, Instant};

    fn wait_poll(history: &mut History) -> Result<(), ChatRunError> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while history.pending.is_some() {
            history.poll()?;
            if history.pending.is_none() {
                return Ok(());
            }
            assert!(Instant::now() < deadline, "history reader timed out");
            thread::yield_now();
        }
        Ok(())
    }

    #[test]
    fn insert_merges_adjacent_overlapping_and_bridging_pages_in_order() {
        let root = tempfile::tempdir().unwrap();
        let db = Arc::new(ChatDatabase::open(root.path().join("chat.sqlite")).unwrap());
        let session = db.create_session("default", None, None).unwrap();
        for index in 0..5 {
            let started = db
                .begin_turn(
                    &session.id,
                    &format!("p-{index}"),
                    ModelIdentity {
                        profile: "default".into(),
                        model: None,
                    },
                    None,
                )
                .unwrap();
            db.complete_turn(
                started.invocation,
                ConversationResult::assistant(format!("r-{index}")),
            )
            .unwrap();
        }
        let mut history = History::default();
        history.insert(db.display_range(&session.id, 7..10).unwrap());
        history.insert(db.display_range(&session.id, 0..3).unwrap());
        assert_eq!(history.pages().len(), 2);
        assert_eq!(history.pages()[0].range, 0..3);
        assert_eq!(history.pages()[1].range, 7..10);

        // Bridging range joins both neighbors into one contiguous sorted page.
        history.insert(db.display_range(&session.id, 3..7).unwrap());
        assert_eq!(history.pages().len(), 1);
        assert_eq!(history.pages()[0].range, 0..10);
        let sequences: Vec<_> = history.pages()[0]
            .messages
            .iter()
            .map(|m| m.sequence)
            .collect();
        assert_eq!(sequences, (0..10).collect::<Vec<_>>());
    }

    #[test]
    fn async_request_handles_stale_clear_and_error_retry_on_scroll() {
        let root = tempfile::tempdir().unwrap();
        let db = Arc::new(ChatDatabase::open(root.path().join("chat.sqlite")).unwrap());
        let session = db.create_session("default", None, None).unwrap();
        let started = db
            .begin_turn(
                &session.id,
                "prompt",
                ModelIdentity {
                    profile: "default".into(),
                    model: None,
                },
                None,
            )
            .unwrap();
        db.complete_turn(started.invocation, ConversationResult::assistant("reply"))
            .unwrap();

        let mut history = History::default();
        // Empty range is ignored.
        history.request(&db, &session.id, 1..1).unwrap();
        assert!(history.pending.is_none());

        // Missing session records failure and suppresses immediate retries until scroll.
        history.request(&db, "missing", 0..2).unwrap();
        assert!(wait_poll(&mut history).is_err());
        assert!(history.pages().is_empty());
        history.request(&db, "missing", 0..2).unwrap();
        assert!(history.pending.is_none());

        // Scrolling clears the failure latch so a valid range can load.
        history.retry_on_scroll();
        history.request(&db, &session.id, 0..2).unwrap();
        wait_poll(&mut history).unwrap();
        assert_eq!(history.pages().len(), 1);
        assert_eq!(history.pages()[0].range, 0..2);

        // Already-covered ranges do not spawn another read.
        history.request(&db, &session.id, 0..1).unwrap();
        assert!(history.pending.is_none());

        // Switching sessions clears history and drops any stale in-flight result.
        history.clear();
        history.request(&db, &session.id, 0..2).unwrap();
        history.clear();
        wait_poll(&mut history).unwrap();
        assert!(history.pages().is_empty());
    }
}
