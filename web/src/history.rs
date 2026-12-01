use mf_web_protocol::{HISTORY_BLOCK, History, Row};
use std::collections::{BTreeMap, HashMap};

/// One scrollable position: a stored record, the first block where records are missing, or the
/// live turn that has not been stored yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    Row(i64),
    Gap(i64),
    Live,
}

#[derive(Clone, Default)]
struct Lookups {
    /// Tool calls that are already on screen, so their result rows need no separate card.
    calls: HashMap<(String, String), i64>,
    /// Where each call's result landed, so the call card can open it.
    results: HashMap<(String, String), i64>,
}

/// The transcript is the stored records the reader has loaded, keyed by sequence. Blocks are
/// fixed sequence ranges, so a reload of any block merges the same records in place.
#[derive(Clone, Default)]
pub struct Transcript {
    rows: BTreeMap<i64, Row>,
    /// The stored range of every block that was loaded, so a tail block that covers records the
    /// reader already has is still known to be complete.
    pages: BTreeMap<i64, (i64, i64)>,
    /// The newest stored sequence; grows when a turn commits.
    tail: i64,
    lookups: Lookups,
    /// Bumped whenever records or block membership change.
    version: u64,
}

impl Transcript {
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Whether records have been loaded at all.
    pub fn is_empty(&self) -> bool {
        self.tail == 0
    }

    pub fn tail(&self) -> i64 {
        self.tail
    }

    fn tail_index(&self) -> Option<i64> {
        (self.tail > 0).then(|| (self.tail - 1).div_euclid(HISTORY_BLOCK))
    }

    /// Whether every stored block up to the tail is complete, so a missing result really is
    /// absent. A block read while it was the tail can be short of the records that later joined
    /// it; only a range that still covers the block counts.
    pub fn complete(&self) -> bool {
        let Some(tail) = self.tail_index() else {
            return false;
        };
        (0..=tail).all(|block| {
            self.pages
                .get(&block)
                .is_some_and(|(_, end)| *end >= ((block + 1) * HISTORY_BLOCK).min(self.tail))
        })
    }

    /// Merge a block; records already held keep their body and only refresh the call index.
    pub fn absorb(&mut self, page: History) {
        for row in page.items {
            if self.rows.contains_key(&row.sequence) {
                // A later block repeats the exchange of a split tool call without its body.
                self.index(&row);
                continue;
            }
            self.index(&row);
            self.rows.insert(row.sequence, row);
        }
        self.pages.insert(page.index, (page.start, page.end));
        self.tail = self.tail.max(page.end);
        self.version += 1;
    }

    fn index(&mut self, row: &Row) {
        for call in &row.calls {
            self.lookups
                .calls
                .insert((row.turn.clone(), call.id.clone()), row.sequence);
        }
        if let mf_web_protocol::Speaker::Tool { id } = &row.speaker {
            self.lookups
                .results
                .insert((row.turn.clone(), id.clone()), row.sequence);
        }
    }

    pub fn row(&self, sequence: i64) -> Option<&Row> {
        self.rows.get(&sequence)
    }

    /// The loaded row that shows a call's result.
    pub fn result(&self, turn: &str, id: &str) -> Option<&Row> {
        let sequence = *self
            .lookups
            .results
            .get(&(turn.to_owned(), id.to_owned()))?;
        self.rows.get(&sequence)
    }

    /// Whether this record paints anything: a result whose call is on screen collapses into
    /// that call's card.
    pub fn renders(&self, row: &Row) -> bool {
        match &row.speaker {
            mf_web_protocol::Speaker::Tool { id } => !self.paired(&row.turn, id),
            _ => true,
        }
    }

    /// Whether an assistant row already carries the call a result row belongs to.
    pub fn paired(&self, turn: &str, id: &str) -> bool {
        self.lookups
            .calls
            .contains_key(&(turn.to_owned(), id.to_owned()))
    }

    /// Every scrollable position from the oldest stored record to the newest.
    pub fn entries(&self) -> Vec<Entry> {
        let Some(tail) = self.tail_index() else {
            return Vec::new();
        };
        let mut entries = Vec::new();
        for block in 0..=tail {
            let Some((start, end)) = self.pages.get(&block).copied() else {
                entries.push(Entry::Gap(block));
                continue;
            };
            // A block read while it was the tail can be short of the records that later joined
            // it; only the current tail may stay partial, because the server refreshes it.
            let expected = ((block + 1) * HISTORY_BLOCK).min(self.tail);
            if block != tail && end < expected {
                entries.push(Entry::Gap(block));
                continue;
            }
            entries.extend(
                (start..end)
                    .filter(|sequence| self.rows.contains_key(sequence))
                    .map(Entry::Row),
            );
        }
        entries
    }
}

/// The first block a gap stands for; `None` for a record.
pub fn gap_block(entry: Entry) -> Option<i64> {
    match entry {
        Entry::Gap(block) => Some(block),
        Entry::Row(_) | Entry::Live => None,
    }
}
