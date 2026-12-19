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
