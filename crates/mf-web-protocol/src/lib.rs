//! Display-only contract between the local chat owner and its browser window.

use serde::{Deserialize, Serialize};

pub const MAX_INPUT_BYTES: usize = 256 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    State { history: Option<u64> },
    Apply { revision: u64, action: Action },
    Sessions { after: Option<String> },
}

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
    /// Independent Markdown bodies in first-seen order; a position is stable within a turn.
    pub preview: Vec<String>,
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
    pub earlier: bool,
    pub items: Vec<Row>,
    pub calls: Vec<ModelCall>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Row {
    pub id: String,
    pub turn: String,
    pub speaker: Speaker,
    pub text: String,
    pub calls: Vec<Tool>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Speaker {
    System,
    User,
    Queued,
    Steering,
    Assistant,
    Tool { id: String },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ModelCall {
    pub turn: String,
    pub model: String,
    pub purpose: Option<String>,
    pub total_tokens: Option<i64>,
    pub elapsed_us: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Tool {
    pub id: String,
    pub name: String,
    pub arguments: String,
}
