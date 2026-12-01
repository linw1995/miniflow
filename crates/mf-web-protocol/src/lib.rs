//! Display-only contract between the local chat owner and its browser window.

use serde::{Deserialize, Serialize};

pub const MAX_INPUT_BYTES: usize = 256 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    State {
        history: Option<u64>,
    },
    Apply {
        revision: u64,
        action: Action,
    },
    Sessions {
        after: Option<String>,
    },
    History {
        session: String,
        block: HistoryBlock,
    },
}

/// Which stored records to read. Blocks are fixed half-open sequence ranges of `HISTORY_BLOCK`
/// records counted from zero, so a reader that reloads a block merges the same records.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryBlock {
    /// The block that holds the newest stored record.
    Tail,
    At(i64),
}

/// Records per history block; a block keeps this size even when the tail one is shorter.
pub const HISTORY_BLOCK: i64 = 40;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    New,
    Switch { id: String },
    Send { text: String },
    Queue { text: String },
    Steer { text: String },
    Withdraw { steering: bool },
    Cancel,
    Retry,
    Save,
    Discard,
    AcceptReturned { id: u64 },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reply {
    State(Box<Snapshot>),
    History(History),
    Sessions {
        items: Vec<Session>,
        next: Option<String>,
    },
    Error {
        message: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub title: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Ready,
    Running,
    Stopping,
    Succeeded,
    Failed,
    Cancelled,
    Unsaved,
}

impl Phase {
    pub fn running(self) -> bool {
        matches!(self, Self::Running | Self::Stopping)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "Ready",
            Self::Running => "Running",
            Self::Stopping => "Cancelling",
            Self::Succeeded => "Saved",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
            Self::Unsaved => "Reply not saved",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReturnedInput {
    pub id: u64,
    pub text: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub revision: u64,
    pub workflow: String,
    pub session: Option<Session>,
    pub phase: Phase,
    pub turn: Option<String>,
    pub elapsed_ms: Option<u64>,
    pub submission: Option<String>,
    /// Live blocks in first-seen order; a position is stable within a turn.
    pub preview: Vec<PreviewBlock>,
    /// Only a retained terminal reply has a footer before it is saved.
    pub retained_footer: Option<TurnFooter>,
    pub detail: Option<String>,
    pub can_steer: bool,
    pub followups: Vec<String>,
    pub steering: Vec<String>,
    pub returned: Option<ReturnedInput>,
    pub history_version: u64,
    /// Omitted when the window already has this version of the committed page.
    pub history: Option<History>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct History {
    /// The block's position in the sequence grid, and its half-open stored range.
    pub index: i64,
    pub start: i64,
    pub end: i64,
    pub items: Vec<Row>,
}

/// One block of a turn's live preview, in the order it first appeared.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PreviewBlock {
    /// Assistant text from one model call; later fragments of the same call extend it.
    Text { text: String },
    /// Arguments may arrive before the provider supplies a tool name.
    ToolCall {
        name: Option<String>,
        arguments: String,
    },
    /// A replaceable snapshot, not a terminal tool result.
    ToolOutput {
        name: Option<String>,
        output: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Row {
    /// The stored message sequence, unique within a session and stable across blocks.
    pub sequence: i64,
    pub id: String,
    pub turn: String,
    pub speaker: Speaker,
    pub text: String,
    pub calls: Vec<Tool>,
    /// The turn footer the terminal surface renders, present only on the final stored record of
    /// a turn, even when the turn spans blocks. The native side formats both variants, so both
    /// surfaces show the same latency and throughput.
    pub footer: Option<TurnFooter>,
}

/// A turn's rates as the native side formats them, in both widths. A browser column is not a
/// terminal cell, so the reader picks the variant for the width it can show.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TurnFooter {
    pub full: String,
    pub compact: String,
    /// The column count at which `full` replaces `compact`, from the shared formatter.
    pub wide_at: u16,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Speaker {
    System,
    User,
    Queued,
    Steering,
    Assistant,
    Tool { id: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Tool {
    pub id: String,
    pub name: String,
    pub arguments: String,
}
