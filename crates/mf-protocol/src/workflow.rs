//! Wire types for ordinary workflow service mode (`mf run <exe> --serve` / `--tui`).

use crate::common::ObservationStream;
use serde::{Deserialize, Serialize};

/// A startup port pre-configured on the server or supplied to a run.
/// Secret values are never serialized back to clients.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConfiguredPort {
    pub name: String,
    pub secret: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
}

/// Restart behavior for an autostart (resident) workflow run after it exits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartPolicy {
    /// Do not automatically restart after exit.
    #[default]
    Never,
    /// Restart with exponential backoff after a failed exit (non-zero status or runtime error).
    OnFailure,
    /// Restart with exponential backoff after any natural exit (succeeded or failed).
    Always,
}

/// Workflow-specific server capabilities and input schema returned in `ServerInfo`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkflowServerInfo {
    /// Serialized `mf_runtime::WorkflowInputSchema`.
    pub input_schema: serde_json::Value,
    /// Server-side startup defaults (with secret port values omitted).
    #[serde(default)]
    pub configured_ports: Vec<ConfiguredPort>,
    pub max_concurrent_runs: usize,
    pub streaming: bool,
    /// Whether the server automatically starts and supervises a resident run of this workflow.
    #[serde(default)]
    pub autostart: bool,
    /// Restart policy applied when a supervised autostart run exits naturally.
    #[serde(default)]
    pub restart_policy: RestartPolicy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl RunState {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunSummary {
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow: Option<String>,
    pub workflow_id: String,
    pub state: RunState,
    pub created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<i64>,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(default)]
    pub inputs: Vec<ConfiguredPort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunsListReply {
    pub runs: Vec<RunSummary>,
}

/// Request body for `POST /api/v1/runs`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartRunRequest {
    /// Target registered flow name (optional when targeting a flow-scoped route or single-flow server).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow: Option<String>,
    /// Qualified `node.port` parameter overrides merged over server defaults.
    #[serde(default)]
    pub inputs: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StartRunReply {
    pub run: RunSummary,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunOutputReply {
    pub run_id: String,
    pub stdout: String,
    pub stderr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunEvent {
    Created {
        run: RunSummary,
    },
    Updated {
        run: RunSummary,
    },
    Output {
        run_id: String,
        stream: ObservationStream,
        text: String,
    },
    Finished {
        run: RunSummary,
    },
}

/// Indexed OTLP span record persisted in the server's observation store.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpanRecord {
    pub run_id: String,
    pub obs_seq: u64,
    pub trace_id: String,
    pub span_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
    pub name: String,
    pub kind: i32,
    pub start_time_unix_ns: i64,
    pub end_time_unix_ns: i64,
    pub duration_ns: i64,
    pub status_code: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_message: Option<String>,
    pub attributes: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunSpansReply {
    pub run_id: String,
    pub spans: Vec<SpanRecord>,
    #[serde(default)]
    pub has_more: bool,
}

/// Indexed OTLP log record persisted in the server's observation store.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LogRecord {
    pub run_id: String,
    pub obs_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,
    pub time_unix_ns: i64,
    pub severity_number: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<serde_json::Value>,
    pub attributes: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunLogsReply {
    pub run_id: String,
    pub logs: Vec<LogRecord>,
    #[serde(default)]
    pub has_more: bool,
}
