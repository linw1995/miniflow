//! Wire types for multi-client chat service mode (`mf run <exe> --chat [--serve] [--web]`).

use crate::common::ObservationRunInfo;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Chat-specific capabilities and active model state returned in `ServerInfo`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatServerInfo {
    pub profile: String,
    pub supports_steering: bool,
    #[serde(default)]
    pub supports_tool_confirmation: bool,
    pub supports_model_selection: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_context_window: Option<u64>,
    #[serde(default)]
    pub loading_default_model: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    pub profile: String,
    pub title: String,
    pub title_source: String,
    pub title_revision: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    pub archived: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub next_sequence: i64,
    pub context_revision: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionListReply {
    pub sessions: Vec<SessionInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_after: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateSessionRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub prompt_title: Option<String>,
    #[serde(default)]
    pub max_title_chars: Option<usize>,
    #[serde(default)]
    pub system: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateSessionRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub archived: Option<bool>,
}

/// Response body for `DELETE /api/v1/sessions/{id}` and `DELETE /api/v1/flows/{flow}/sessions/{id}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteSessionReply {
    pub id: String,
    pub removed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionPhase {
    #[default]
    Ready,
    Running,
    Stopping,
    Succeeded,
    Failed,
    Cancelled,
    Unsaved,
}

impl SessionPhase {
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvocationInfo {
    pub session_id: String,
    pub turn_id: String,
    pub call_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingEntry {
    pub id: u64,
    pub text: String,
    pub preview: String,
    #[serde(default)]
    pub is_reload: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReturnedInputKind {
    #[default]
    NextTurn,
    Steering,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReturnedInput {
    pub id: u64,
    pub text: String,
    #[serde(default)]
    pub kind: ReturnedInputKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation: Option<InvocationInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_client_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnFooter {
    pub full: String,
    pub compact: String,
    pub wide_at: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CompactionStatusDto {
    Attempted,
    Failed,
    Checkpoint {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<u64>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserPlacementDto {
    #[default]
    Prompt,
    Steering,
    Queued,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutionPhaseDto {
    Running,
    Succeeded,
    Failed,
    Interrupted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolExecutionDto {
    pub id: String,
    pub name: String,
    pub phase: ToolExecutionPhaseDto,
    pub elapsed_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolConfirmationDto {
    pub id: String,
    pub invocation: InvocationInfo,
    pub tool_call_id: String,
    pub tool_name: String,
    pub arguments: serde_json::Value,
    pub decision: String,
    pub risk_level: String,
    pub user_authorization: String,
    pub rationale: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCallFrameDto {
    pub model_call_id: String,
    pub tool_call_id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRunSummaryDto {
    pub id: String,
    pub turn_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run_id: Option<String>,
    pub parent_model_call_id: String,
    pub parent_tool_call_id: String,
    pub agent_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub depth: i64,
    pub state: String,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub message_count: i64,
    pub assistant_rounds: i64,
    pub tool_call_count: i64,
    pub child_run_count: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
    pub llm_calls: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallPreviewDto {
    pub index: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub output: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewSegmentDto {
    pub model_call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<ToolCallPreviewDto>,
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiveSubAgentRunDto {
    pub call_path: Vec<AgentCallFrameDto>,
    pub call_path_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_call_path_key: Option<String>,
    pub parent_tool_call_id: String,
    pub agent_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Serialized `mfn_llm::ChatMessage` entries.
    #[serde(default)]
    pub messages: Vec<serde_json::Value>,
    #[serde(default)]
    pub active_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tool_output: Option<String>,
    pub assistant_rounds: usize,
    pub tool_call_count: usize,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
    pub llm_calls: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LivePreviewSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation: Option<InvocationInfo>,
    #[serde(default)]
    pub segments: Vec<PreviewSegmentDto>,
    #[serde(default)]
    pub subagents: Vec<LiveSubAgentRunDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(default)]
    pub incomplete: bool,
    pub revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayToolDto {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DisplayMessageDto {
    User {
        content: String,
        placement: UserPlacementDto,
    },
    System {
        content: String,
    },
    Assistant {
        content: String,
        #[serde(default)]
        tools: Vec<DisplayToolDto>,
    },
    ToolResult {
        id: String,
        content: String,
        bytes: usize,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DisplayRecordDto {
    pub id: String,
    pub turn_id: String,
    pub sequence: i64,
    pub turn_state: String,
    pub ends_turn: bool,
    pub message: DisplayMessageDto,
    #[serde(default)]
    pub unfinished: Vec<PreviewSegmentDto>,
    /// Serialized `mf_chat::CallUsage` values attached to the turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usages: Option<Vec<serde_json::Value>>,
    /// Pre-formatted wide/compact turn footer for surfaces without `mf-chat`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub footer: Option<TurnFooter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionStatusDto>,
    #[serde(default)]
    pub subagents: Vec<AgentRunSummaryDto>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DisplayPageReply {
    pub range_start: i64,
    pub range_end: i64,
    pub next_sequence: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(default)]
    pub messages: Vec<DisplayRecordDto>,
}

/// Summary of an uncommitted terminal reply waiting for Save or Discard.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetainedSummary {
    pub invocation: InvocationInfo,
    pub status: String,
    #[serde(default)]
    pub messages: Vec<DisplayMessageDto>,
    #[serde(default)]
    pub usages: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub footer: Option<TurnFooter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionStatusDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub can_save: bool,
    /// Serialized `mf_chat::ConversationResult` when retained in memory for recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub session: SessionInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow: Option<String>,
    pub revision: u64,
    pub event_seq: u64,
    pub history_version: u64,
    pub phase: SessionPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_invocation: Option<InvocationInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_placement: Option<UserPlacementDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default)]
    pub compacting: bool,
    #[serde(default)]
    pub can_steer: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub preview: LivePreviewSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained: Option<RetainedSummary>,
    #[serde(default)]
    pub followups: Vec<PendingEntry>,
    #[serde(default)]
    pub steering: Vec<PendingEntry>,
    #[serde(default)]
    pub returned: Vec<ReturnedInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<ObservationRunInfo>,
    #[serde(default)]
    pub tool_executions: BTreeMap<String, ToolExecutionDto>,
    #[serde(default)]
    pub pending_confirmations: Vec<ToolConfirmationDto>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentRunMessageDto {
    pub id: String,
    pub run_id: String,
    pub sequence: i64,
    pub message: DisplayMessageDto,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentRunPageReply {
    pub run: AgentRunSummaryDto,
    pub range_start: i64,
    pub range_end: i64,
    pub messages: Vec<AgentRunMessageDto>,
    #[serde(default)]
    pub unfinished: Vec<PreviewSegmentDto>,
    /// Serialized `mf_chat::CallUsage` entries.
    #[serde(default)]
    pub usages: Vec<serde_json::Value>,
    #[serde(default)]
    pub children: Vec<AgentRunSummaryDto>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInfoDto {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owned_by: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelsListReply {
    pub models: Vec<ModelInfoDto>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectModelRequest {
    pub model: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SelectModelReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitTurnRequest {
    pub prompt: String,
    #[serde(default)]
    pub expected_revision: Option<u64>,
    #[serde(default)]
    pub queue_if_busy: bool,
    #[serde(default)]
    pub client_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubmitTurnReply {
    Started {
        invocation: InvocationInfo,
        snapshot: Box<SessionSnapshot>,
    },
    Queued {
        id: u64,
        snapshot: Box<SessionSnapshot>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueInputRequest {
    pub text: String,
    #[serde(default)]
    pub expected_revision: Option<u64>,
    #[serde(default)]
    pub client_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueueInputReply {
    pub id: u64,
    pub snapshot: Box<SessionSnapshot>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SteerInputRequest {
    pub text: String,
    #[serde(default)]
    pub expected_revision: Option<u64>,
    #[serde(default)]
    pub client_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SteerInputReply {
    pub id: u64,
    pub snapshot: Box<SessionSnapshot>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WithdrawRequest {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub client_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WithdrawReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub snapshot: Box<SessionSnapshot>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetryTurnRequest {
    #[serde(default)]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub expected_revision: Option<u64>,
    #[serde(default)]
    pub client_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryAction {
    Save,
    Discard,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryRequest {
    pub action: RecoveryAction,
    #[serde(default)]
    pub expected_revision: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RespondToolConfirmationRequest {
    pub approved: bool,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub expected_revision: Option<u64>,
    #[serde(default)]
    pub client_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RespondToolConfirmationReply {
    pub snapshot: Box<SessionSnapshot>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionEventEnvelope {
    pub session_id: String,
    pub seq: u64,
    pub revision: u64,
    pub event: SessionEvent,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionEvent {
    Submitted {
        session: SessionInfo,
        invocation: InvocationInfo,
        prompt: String,
        placement: UserPlacementDto,
    },
    NextTurnClaimed {
        id: u64,
        invocation: InvocationInfo,
    },
    /// Serialized `mf_chat::PreviewDelta`.
    PreviewDelta {
        invocation: InvocationInfo,
        delta: serde_json::Value,
    },
    CompactingChanged {
        invocation: InvocationInfo,
        active: bool,
    },
    QueueUpdated {
        followups: Vec<PendingEntry>,
        steering: Vec<PendingEntry>,
    },
    ToolExecutionUpdated {
        invocation: InvocationInfo,
        execution: ToolExecutionDto,
    },
    ToolConfirmationsUpdated {
        confirmations: Vec<ToolConfirmationDto>,
    },
    TurnFinished {
        invocation: InvocationInfo,
        phase: SessionPhase,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        notice: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        diagnostics: Vec<String>,
        /// Serialized `mf_chat::ConversationResult` for committed or retained completions.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<serde_json::Value>,
        #[serde(default)]
        saved: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        elapsed_ms: Option<u64>,
        history_version: u64,
        next_sequence: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_tokens: Option<u64>,
        session: Box<SessionInfo>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retained: Option<Box<RetainedSummary>>,
        #[serde(default)]
        stderr: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capture_error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<i32>,
    },
    UnsentReturned {
        returned: ReturnedInput,
    },
    SessionUpdated {
        session: SessionInfo,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_requests_reject_unknown_fields() {
        let bad = serde_json::from_str::<SubmitTurnRequest>(r#"{"prompt":"hi","unexpected":true}"#);
        assert!(bad.is_err());
    }

    #[test]
    fn session_phase_running_and_labels() {
        let cases = [
            (SessionPhase::Ready, false, "Ready"),
            (SessionPhase::Running, true, "Running"),
            (SessionPhase::Stopping, true, "Cancelling"),
            (SessionPhase::Succeeded, false, "Saved"),
            (SessionPhase::Failed, false, "Failed"),
            (SessionPhase::Cancelled, false, "Cancelled"),
            (SessionPhase::Unsaved, false, "Reply not saved"),
        ];
        for (phase, running, label) in cases {
            assert_eq!(phase.running(), running);
            assert_eq!(phase.label(), label);
        }
    }
}
