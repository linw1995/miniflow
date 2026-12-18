//! Reloadable display indexes; drafts are separate from audit and model-context messages.

pub(crate) mod drafts;
pub(crate) use drafts::settle as settle_drafts;
pub use drafts::{DraftWriter, PreviewCoverage, PreviewSegment, ToolCallPreview};

#[cfg(test)]
mod tests;
mod text;
pub use text::{Fragments, Text};

use crate::{
    CallUsage, ChatDatabase, ChatError, ChatMessage, Invocation,
    error::*,
    schema::{context_revisions, messages, turns},
    session, storage,
};
use diesel::{connection::SimpleConnection, dsl::sql, prelude::*, sql_types};
use snafu::{OptionExt, ResultExt, ensure};
use std::{
    collections::BTreeMap,
    ops::Range,
    path::Path,
    sync::{Arc, Mutex},
};

#[derive(Debug)]
pub struct Tool {
    pub id: String,
    pub name: String,
    pub arguments: Text,
}

/// Where a user message entered the authoritative display exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserPlacement {
    Prompt,
    Steering,
    Queued,
}

impl UserPlacement {
    pub fn admitted(queued: bool) -> Self {
        if queued { Self::Queued } else { Self::Prompt }
    }

    fn observe(&mut self, message: &Message) {
        match message {
            Message::ToolResult { .. } => *self = Self::Steering,
            Message::Assistant { .. } => *self = Self::Queued,
            Message::System(_) => *self = Self::Prompt,
            // All consecutive users belong to the same reply boundary.
            Message::User { .. } => {}
        }
    }
}

#[derive(Debug)]
pub enum Message {
    User {
        content: Text,
        placement: UserPlacement,
    },
    System(Text),
    Assistant {
        content: Text,
        tools: Vec<Tool>,
    },
    ToolResult {
        id: String,
        content: Text,
        bytes: usize,
    },
}

impl Message {
    pub fn content(&self) -> &Text {
        match self {
            Self::User { content: text, .. }
            | Self::System(text)
            | Self::Assistant { content: text, .. }
            | Self::ToolResult { content: text, .. } => text,
        }
    }
}

/// Presentation facts, not a Flow output. A summary request alone does not prove that its
/// result was accepted or that the turn published a replacement context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionStatus {
    Attempted,
    Failed,
    Checkpoint { tokens_before: Option<u64> },
}

impl CompactionStatus {
    fn from_facts(
        usages: &[CallUsage],
        checkpoint: bool,
        tokens_before: Option<u64>,
    ) -> Option<Self> {
        let mut attempted = false;
        let mut failed = false;
        for call in usages.iter().filter(|call| {
            call.attribution.as_ref().and_then(|a| a.purpose.as_deref()) == Some("compaction")
        }) {
            attempted = true;
            failed |= call.error.is_some();
        }
        if checkpoint && (tokens_before.is_some() || (attempted && !failed)) {
            Some(Self::Checkpoint { tokens_before })
        } else if failed {
            Some(Self::Failed)
        } else {
            attempted.then_some(Self::Attempted)
        }
    }
}

impl crate::ConversationResult {
    /// Classifies the proposed update. It is not a saved checkpoint until settlement commits.
    pub fn compaction_status(&self) -> Option<CompactionStatus> {
        let checkpoint = matches!(self.update, crate::MessageUpdate::ReplaceContext { .. })
            && self.status == "succeeded";
        let tokens_before = match &self.update {
            crate::MessageUpdate::ReplaceContext {
                context_messages, ..
            } => context_messages.iter().find_map(|message| {
                let ChatMessage::User {
                    metadata: Some(metadata),
                    ..
                } = message
                else {
                    return None;
                };
                metadata.get("compaction")?.get("tokens_before")?.as_u64()
            }),
            _ => None,
        };
        CompactionStatus::from_facts(&self.usages, checkpoint, tokens_before)
    }
}

#[derive(Debug)]
pub struct Record {
    pub id: Arc<str>,
    pub turn_id: String,
    pub sequence: i64,
    pub message: Message,
    pub turn_state: String,
    /// The last stored record of this turn at the time this header was indexed.
    pub ends_turn: bool,
    pub unfinished: Vec<Arc<PreviewSegment>>,
    pub usages: Option<Vec<CallUsage>>,
    /// Turn-level fact, attached to the first visible record of that turn on the page.
    pub compaction: Option<CompactionStatus>,
    /// Turn-level sub-agent run summaries, attached to the first visible record of that turn.
    pub subagents: Vec<crate::AgentRunSummary>,
}

impl Record {
    fn same_turn(&self, other: &Self) -> bool {
        self.turn_id == other.turn_id
    }
}

#[derive(Debug)]
pub struct Page {
    /// Sequence interval covered by this query, including holes with no audit row.
    pub range: Range<i64>,
    pub messages: Vec<Record>,
}

/// A nonempty slice of a turn. A page boundary can cut through the turn at either end.
pub struct TurnSlice<'a> {
    pub id: &'a str,
    pub state: &'a str,
    /// Whether the final record in this slice ended the turn when it was indexed.
    pub ends_turn: bool,
    pub records: &'a [Record],
    pub usages: Option<&'a [CallUsage]>,
    pub compaction: Option<CompactionStatus>,
    pub unfinished: &'a [Arc<PreviewSegment>],
    pub subagents: &'a [crate::AgentRunSummary],
}

impl Page {
    pub fn turns(&self) -> impl Iterator<Item = TurnSlice<'_>> {
        self.messages.chunk_by(Record::same_turn).map(|records| {
            let last = records.last().unwrap();
            TurnSlice {
                id: &last.turn_id,
                state: &last.turn_state,
                ends_turn: last.ends_turn,
                records,
                // Joined pages can include a prefix indexed before this turn settled.
                usages: records
                    .iter()
                    .rev()
                    .find_map(|record| record.usages.as_deref()),
                compaction: records.iter().rev().find_map(|record| record.compaction),
                unfinished: &last.unfinished,
                subagents: records
                    .iter()
                    .rev()
                    .find(|record| !record.subagents.is_empty())
                    .map_or(&[], |record| record.subagents.as_slice()),
            }
        })
    }
}

// Browsing more history must not keep another SQLite connection open for every page.
// Text handles share a query-only connection, not the database ownership lock.
#[derive(Clone)]
pub(crate) struct Reader(Arc<Mutex<SqliteConnection>>);

impl std::fmt::Debug for Reader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Reader")
    }
}

impl Reader {
    pub(crate) fn open(path: &Path) -> Result<Self, ChatError> {
        let mut conn = storage::connect(path)?;
        conn.batch_execute("PRAGMA query_only = ON; PRAGMA cache_size = -512;")
            .context(DatabaseSnafu {
                operation: "configure display reader",
            })?;
        Ok(Self(Arc::new(Mutex::new(conn))))
    }
}

#[derive(Queryable)]
struct Header {
    id: String,
    turn_id: String,
    sequence: i64,
    state: String,
    ends_turn: bool,
    role: String,
    bytes: i64,
    tool_id: Option<String>,
    calls: String,
    queued_admission: Option<bool>,
}

enum Window<'a> {
    Page { limit: usize, after: i64 },
    Range(Range<i64>),
    Reply { turn: &'a str },
}

enum PageWindow {
    Page { limit: usize, after: i64 },
    Range(Range<i64>),
}

impl Header {
    fn load(
        conn: &mut SqliteConnection,
        session: &str,
        window: Window<'_>,
        reader: &Reader,
    ) -> Result<Vec<Record>, ChatError> {
        let query = messages::table.inner_join(turns::table)
            .filter(messages::session_id.eq(session))
            .select((messages::id, messages::turn_id, messages::sequence, turns::state,
                sql::<sql_types::Bool>("NOT EXISTS (SELECT 1 FROM messages later WHERE later.turn_id = messages.turn_id AND later.sequence > messages.sequence)"),
                sql::<sql_types::Text>("payload ->> '$.role'"),
                sql::<sql_types::BigInt>("length(CAST(payload ->> '$.content' AS BLOB))"),
                sql::<sql_types::Nullable<sql_types::Text>>("payload ->> '$.tool_call_id'"),
                sql::<sql_types::Text>("(SELECT json_group_array(json_object('id', value ->> '$.id', 'name', value ->> '$.name') ORDER BY key) FROM json_each(messages.payload, '$.tool_calls') WHERE type = 'object')"),
                sql::<sql_types::Nullable<sql_types::Bool>>("CASE WHEN messages.sequence = turns.sequence THEN EXISTS (
                    SELECT 1 FROM model_calls WHERE turn_id = turns.id AND purpose = 'conversation' AND metadata ->> '$.queued_prompt' = 1
                ) END")))
            .order(messages::sequence.asc()).into_boxed();
        let query = match window {
            Window::Page { limit, after } => query
                .filter(messages::sequence.gt(after))
                .limit(limit as i64),
            Window::Range(range) => query
                .filter(messages::sequence.ge(range.start))
                .filter(messages::sequence.lt(range.end)),
            // Admission owns turns.sequence; only subsequent audit rows are the reply.
            Window::Reply { turn } => query
                .filter(messages::turn_id.eq(turn))
                .filter(messages::sequence.gt(turns::sequence)),
        };
        let headers = query.load::<Self>(conn).context(DatabaseSnafu {
            operation: "read chat display index",
        })?;
        let mut placement = UserPlacement::Prompt;
        if let Some(first) = headers.first()
            && first.role == "user"
            && first.queued_admission.is_none()
        {
            // A keyset page can start in the middle of a batch of identical user messages.
            let role = sql::<sql_types::Text>("payload ->> '$.role'");
            let after_tool = messages::table
                .filter(messages::turn_id.eq(&first.turn_id))
                .filter(messages::sequence.lt(first.sequence))
                .filter(role.clone().ne("user"))
                .order(messages::sequence.desc())
                .select(role.eq("tool"))
                .first::<bool>(conn)
                .context(DatabaseSnafu {
                    operation: "read preceding reply boundary",
                })?;
            placement = if after_tool {
                UserPlacement::Steering
            } else {
                UserPlacement::Queued
            };
        }
        headers
            .into_iter()
            .map(|header| {
                if let Some(queued) = header.queued_admission {
                    placement = UserPlacement::admitted(queued);
                }
                let record = header.into_record(reader, placement)?;
                placement.observe(&record.message);
                Ok(record)
            })
            .collect()
    }

    fn into_record(self, reader: &Reader, placement: UserPlacement) -> Result<Record, ChatError> {
        let id: Arc<str> = self.id.into();
        let bytes = usize::try_from(self.bytes).context(IntegerSnafu {
            operation: "size saved message",
        })?;
        let content = if bytes == 0 {
            Text::default()
        } else {
            reader.message_text(&id, None)
        };
        let message = match self.role.as_str() {
            "user" => Message::User { content, placement },
            "system" => Message::System(content),
            "assistant" => {
                #[derive(serde::Deserialize)]
                struct Hint {
                    id: String,
                    name: String,
                }
                let calls: Vec<Hint> = serde_json::from_str(&self.calls).context(JsonSnafu)?;
                let tools = calls
                    .into_iter()
                    .enumerate()
                    .map(|(index, hint)| Tool {
                        id: hint.id,
                        name: hint.name,
                        arguments: reader.message_text(&id, Some(index)),
                    })
                    .collect();
                Message::Assistant { content, tools }
            }
            "tool" => Message::ToolResult {
                id: self.tool_id.context(InvalidSnafu {
                    field: "tool result",
                    reason: "missing tool call id",
                })?,
                content,
                bytes,
            },
            _ => {
                return InvalidSnafu {
                    field: "display index",
                    reason: "unknown message role",
                }
                .fail();
            }
        };
        Ok(Record {
            id,
            sequence: self.sequence,
            unfinished: Vec::new(),
            usages: None,
            compaction: None,
            subagents: Vec::new(),
            turn_id: self.turn_id,
            turn_state: self.state,
            ends_turn: self.ends_turn,
            message,
        })
    }
}

fn page_checkpoints(
    conn: &mut SqliteConnection,
    session: &str,
    turn_ids: &[&str],
) -> Result<BTreeMap<String, Option<u64>>, ChatError> {
    // Project only the optional counter for actual replacement revisions, not entire snapshots.
    let tokens_before = sql::<sql_types::Nullable<sql_types::BigInt>>(
        "(SELECT value ->> '$.metadata.compaction.tokens_before' FROM json_each(context_revisions.snapshot)
          WHERE value ->> '$.role' = 'user' AND json_type(value, '$.metadata.compaction.tokens_before') = 'integer'
          AND value ->> '$.metadata.compaction.tokens_before' >= 0 LIMIT 1)",
    );
    let rows = context_revisions::table
        .filter(context_revisions::session_id.eq(session))
        .filter(context_revisions::turn_id.eq_any(turn_ids))
        .filter(context_revisions::operation.eq("checkpoint"))
        .select((context_revisions::turn_id.assume_not_null(), tokens_before))
        .load::<(String, Option<i64>)>(conn)
        .context(DatabaseSnafu {
            operation: "read display checkpoint markers",
        })?;
    Ok(rows
        .into_iter()
        .map(|(turn, tokens)| (turn, tokens.and_then(|n| u64::try_from(n).ok())))
        .collect())
}

impl ChatDatabase {
    fn history_reader(&self) -> Result<Reader, ChatError> {
        let mut slot = self.display_reader.lock().unwrap();
        if let Some(reader) = &*slot {
            return Ok(reader.clone());
        }
        let reader = Reader::open(self.path())?;
        *slot = Some(reader.clone());
        Ok(reader)
    }

    /// Read only the headers within a bounded half-open interval, even across sequence holes.
    /// The returned `Page::range` is clamped to `session.next_sequence` from the same snapshot
    /// so unallocated future sequences are never reported as covered holes.
    pub fn display_range(&self, id: &str, range: Range<i64>) -> Result<Page, ChatError> {
        ensure!(
            range.start >= 0
                && range.end >= range.start
                && range.end - range.start <= session::MAX_PAGE_SIZE as i64,
            InvalidSnafu {
                field: "history range",
                reason: "requires a bounded nonnegative sequence interval"
            }
        );
        self.display_window(id, PageWindow::Range(range))
    }

    /// Like `messages`, but does not deserialize message bodies, metadata or tool arguments.
    pub fn display_page(
        &self,
        id: &str,
        limit: usize,
        after_sequence: Option<i64>,
    ) -> Result<Page, ChatError> {
        session::validate_page(limit)?;
        let after = after_sequence.unwrap_or(-1);
        self.display_window(id, PageWindow::Page { limit, after })
    }

    fn display_window(&self, id: &str, window: PageWindow) -> Result<Page, ChatError> {
        let reader = self.history_reader()?;
        reader.0.lock().unwrap().transaction(|conn| {
            let session = session::load(conn, id)?;
            let (query_window, covered, limit) = match window {
                PageWindow::Range(range) => {
                    let start = range.start.min(session.next_sequence);
                    let end = range.end.min(session.next_sequence);
                    (Window::Range(start..end), start..end, None)
                }
                PageWindow::Page { limit, after } => {
                    let start = after.saturating_add(1).clamp(0, session.next_sequence);
                    (
                        Window::Page { limit, after },
                        start..session.next_sequence,
                        Some(limit),
                    )
                }
            };
            if covered.is_empty() {
                return Ok(Page {
                    range: covered,
                    messages: Vec::new(),
                });
            }
            let mut messages = Header::load(conn, id, query_window, &reader)?;
            let end = match (limit, messages.last()) {
                (Some(limit), Some(last)) if messages.len() == limit => {
                    last.sequence.saturating_add(1).min(session.next_sequence)
                }
                _ => covered.end,
            };
            let range = covered.start..end;
            if messages.is_empty() {
                return Ok(Page { range, messages });
            }
            let turn_ids: Vec<_> = messages
                .chunk_by(Record::same_turn)
                .map(|records| records[0].turn_id.as_str())
                .collect();
            let mut checkpoints = page_checkpoints(conn, id, &turn_ids)?;
            let mut subagents = crate::subagent::load_turn_runs(conn, &turn_ids)?;
            let mut usages = session::page_usages(conn, id, turn_ids)?;
            for records in messages.chunk_by_mut(Record::same_turn) {
                let first = &mut records[0];
                first.usages = usages.remove(&first.turn_id);
                first.subagents = subagents.remove(&first.turn_id).unwrap_or_default();
                let checkpoint = checkpoints.remove(&first.turn_id);
                first.compaction = CompactionStatus::from_facts(
                    first.usages.as_deref().unwrap_or_default(),
                    checkpoint.is_some(),
                    checkpoint.flatten(),
                );
                let tail = records.last_mut().expect("nonempty turn group");
                if tail.ends_turn
                    && matches!(
                        tail.turn_state.as_str(),
                        "interrupted" | "failed" | "cancelled"
                    )
                {
                    tail.unfinished = drafts::unfinished(conn, &reader, &tail.turn_id)?;
                }
            }
            Ok(Page { range, messages })
        })
    }

    /// Present a committed reply immediately without restaging its bodies or waiting for page navigation.
    pub fn display_reply(
        &self,
        invocation: &Invocation,
        expected_messages: usize,
    ) -> Result<Vec<Message>, ChatError> {
        let reader = self.history_reader()?;
        let records = reader.0.lock().unwrap().transaction(|conn| {
            Header::load(
                conn,
                &invocation.session_id,
                Window::Reply {
                    turn: &invocation.turn_id,
                },
                &reader,
            )
        })?;
        ensure!(
            records.len() == expected_messages,
            InvalidSnafu {
                field: "committed reply",
                reason: "display index disagrees with settlement"
            }
        );
        Ok(records.into_iter().map(|r| r.message).collect())
    }

    /// Read one persisted message body (or formatted tool call argument) scoped to `session_id`.
    pub fn message_body(
        &self,
        session_id: &str,
        message_id: &str,
        argument: Option<usize>,
    ) -> Result<String, ChatError> {
        let reader = self.history_reader()?;
        let belongs: Option<String> = {
            let conn = &mut *reader.0.lock().unwrap();
            messages::table
                .filter(messages::id.eq(message_id))
                .filter(messages::session_id.eq(session_id))
                .select(messages::id)
                .first(conn)
                .optional()
                .context(DatabaseSnafu {
                    operation: "verify message ownership",
                })?
        };
        ensure!(
            belongs.is_some(),
            InvalidSnafu {
                field: "message_id",
                reason: "message not found in session"
            }
        );
        let id: Arc<str> = Arc::from(message_id);
        reader.message_text(&id, argument).load()
    }
}

/// Stage an authoritative reply while its history page is loading, or while save-only
/// recovery is pending. A scratch failure must not hide or invalidate that reply.
pub fn stage(messages: Vec<ChatMessage>) -> (Vec<Message>, Option<ChatError>) {
    if messages.is_empty() {
        return (Vec::new(), None);
    }
    stage_with(messages, Fragments::open())
}

fn stage_with(
    messages: Vec<ChatMessage>,
    mut store: Result<Fragments, ChatError>,
) -> (Vec<Message>, Option<ChatError>) {
    let mut text = |value: String| {
        if let Ok(db) = &store {
            match db.append(&Text::default(), &value) {
                Ok(handle) => return handle,
                Err(error) => store = Err(error),
            }
        }
        Text::inline(value)
    };
    let mut placement = UserPlacement::Prompt;
    let messages = messages
        .into_iter()
        .map(|message| {
            let message = match message {
                ChatMessage::User { content, .. } => Message::User {
                    content: text(content),
                    placement,
                },
                ChatMessage::System { content, .. } => Message::System(text(content)),
                ChatMessage::ToolResult {
                    tool_call_id: id,
                    content,
                    ..
                } => Message::ToolResult {
                    id,
                    bytes: content.len(),
                    content: text(content),
                },
                ChatMessage::Assistant {
                    content,
                    tool_calls,
                    ..
                } => Message::Assistant {
                    content: text(content),
                    tools: tool_calls
                        .into_iter()
                        .flatten()
                        .map(|call| Tool {
                            id: call.id,
                            name: call.name,
                            arguments: text(
                                serde_json::to_string_pretty(&call.arguments)
                                    .unwrap_or_else(|e| format!("[Arguments unavailable: {e}]")),
                            ),
                        })
                        .collect(),
                },
            };
            placement.observe(&message);
            message
        })
        .collect();
    (messages, store.err())
}
