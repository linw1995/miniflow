//! Wire types for multi-flow server management (`mf serve` and `/api/v1/flows/*`).

use crate::{
    chat::ChatServerInfo,
    common::ReloadDisposition,
    workflow::{RestartPolicy, WorkflowServerInfo},
};
use serde::{Deserialize, Serialize};

/// Execution mode of a registered flow hosted on a miniflow server.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlowKind {
    Workflow,
    Chat,
}

/// Distribution compilation mode requested for a workflow.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompileMode {
    #[default]
    Static,
    Actor,
}

/// Metadata and capabilities of a single flow registered on the server.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FlowInfo {
    pub name: String,
    pub kind: FlowKind,
    pub executable: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<String>,
    pub workflow_id: String,
    /// Serialized `mf_telemetry::description::WorkflowDescription`.
    pub description: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<WorkflowServerInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<ChatServerInfo>,
    pub registered_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FlowsListReply {
    pub flows: Vec<FlowInfo>,
}

/// Request body for `POST /api/v1/flows` (register a compiled workflow executable).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterFlowRequest {
    pub name: String,
    pub kind: FlowKind,
    pub executable: String,
    #[serde(default)]
    pub arguments: Vec<String>,
    #[serde(default)]
    pub inputs: Option<String>,
    #[serde(default)]
    pub inputs_file: Option<String>,
    #[serde(default)]
    pub verbose: u8,
    #[serde(default)]
    pub chat_db: Option<String>,
    #[serde(default)]
    pub chat_profile: Option<String>,
    #[serde(default)]
    pub max_concurrent_runs: Option<usize>,
    #[serde(default)]
    pub max_active_sessions: Option<usize>,
    /// Automatically start and supervise a resident run of this workflow flow.
    #[serde(default)]
    pub autostart: bool,
    /// Restart policy for autostart runs (`never`, `on_failure`, or `always`).
    /// Defaults to `on_failure` when `autostart` is true and omitted.
    #[serde(default)]
    pub restart_policy: Option<RestartPolicy>,
    #[serde(default)]
    pub replace: bool,
}

fn default_telemetry() -> bool {
    true
}

/// Request body for `POST /api/v1/flows/compile` (compile a JSON definition and register it).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompileFlowRequest {
    pub name: String,
    pub kind: FlowKind,
    /// Path to a workflow definition JSON file on disk (mutually exclusive with `definition`).
    #[serde(default)]
    pub definition_path: Option<String>,
    /// Inline workflow definition JSON (mutually exclusive with `definition_path`).
    #[serde(default)]
    pub definition: Option<serde_json::Value>,
    /// Optional output executable path; defaults to the server's managed artifacts directory.
    #[serde(default)]
    pub output: Option<String>,
    /// Optional reusable build directory; defaults to the server's managed build directory.
    #[serde(default)]
    pub build_dir: Option<String>,
    #[serde(default)]
    pub locked: bool,
    #[serde(default = "default_telemetry")]
    pub telemetry: bool,
    /// Distribution mode (`static` or `actor`). Defaults to the server's configured mode (`static`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<CompileMode>,
    /// Copy required Node Actor binaries into `<output>.actors/` when compiling in `actor` mode.
    #[serde(default)]
    pub bundle_actors: bool,
    #[serde(default)]
    pub arguments: Vec<String>,
    #[serde(default)]
    pub inputs: Option<String>,
    #[serde(default)]
    pub inputs_file: Option<String>,
    #[serde(default)]
    pub verbose: u8,
    #[serde(default)]
    pub chat_db: Option<String>,
    #[serde(default)]
    pub chat_profile: Option<String>,
    #[serde(default)]
    pub max_concurrent_runs: Option<usize>,
    #[serde(default)]
    pub max_active_sessions: Option<usize>,
    /// Automatically start and supervise a resident run of this workflow flow.
    #[serde(default)]
    pub autostart: bool,
    /// Restart policy for autostart runs (`never`, `on_failure`, or `always`).
    /// Defaults to `on_failure` when `autostart` is true and omitted.
    #[serde(default)]
    pub restart_policy: Option<RestartPolicy>,
    #[serde(default)]
    pub replace: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FlowReloadReply {
    pub flow: String,
    pub disposition: ReloadDisposition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info: Option<Box<FlowInfo>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnregisterFlowReply {
    pub name: String,
    pub removed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compile_flow_request_defaults_telemetry_to_true() {
        let req: CompileFlowRequest = serde_json::from_value(json!({
            "name": "demo",
            "kind": "workflow",
            "definition_path": "/tmp/demo.json"
        }))
        .unwrap();
        assert!(req.telemetry);
        assert!(!req.locked);
        assert!(!req.autostart);
        assert_eq!(req.restart_policy, None);
        assert!(!req.replace);
        assert_eq!(req.kind, FlowKind::Workflow);
    }

    #[test]
    fn autostart_and_restart_policy_round_trip() {
        let req: RegisterFlowRequest = serde_json::from_value(json!({
            "name": "resident",
            "kind": "workflow",
            "executable": "/tmp/resident",
            "autostart": true,
            "restart_policy": "always"
        }))
        .unwrap();
        assert!(req.autostart);
        assert_eq!(req.restart_policy, Some(RestartPolicy::Always));

        let info: WorkflowServerInfo = serde_json::from_value(json!({
            "input_schema": {},
            "max_concurrent_runs": 2,
            "streaming": false
        }))
        .unwrap();
        assert!(!info.autostart);
        assert_eq!(info.restart_policy, RestartPolicy::Never);
    }

    #[test]
    fn register_flow_request_rejects_unknown_fields() {
        let err = serde_json::from_value::<RegisterFlowRequest>(json!({
            "name": "demo",
            "kind": "chat",
            "executable": "/tmp/demo",
            "unexpected": true
        }))
        .unwrap_err();
        assert!(err.to_string().contains("unknown field"));
    }
}
