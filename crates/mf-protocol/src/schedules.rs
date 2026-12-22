//! Wire types for scheduled task management (`/api/v1/schedules*` and `/api/v1/flows/{flow}/schedules*`).

use serde::{Deserialize, Serialize};

/// Lifecycle state of a registered schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleState {
    /// Enabled and waiting for its next scheduled firing window.
    Active,
    /// Temporarily disabled (`enabled = false`); will not fire until re-enabled.
    Paused,
    /// One-shot schedule that has already been dispatched.
    Completed,
    /// One-shot schedule whose firing window passed without dispatching.
    Expired,
}

/// Result classification of the most recent firing attempt for a schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleDispatchStatus {
    /// Target workflow run or chat turn started immediately.
    Dispatched,
    /// Target chat turn was queued on a busy session (`queue_if_busy = true`).
    Queued,
    /// Target remained busy/at capacity through the entire firing window.
    SkippedBusy,
    /// Firing window expired before the scheduler could attempt dispatch (e.g. during downtime).
    MissedWindow,
    /// Dispatch failed due to a non-retryable error (e.g. missing flow or invalid payload).
    DispatchFailed,
}

/// Target execution payload stored with a schedule.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduleTarget {
    /// Start a workflow run on a registered `workflow` flow.
    Workflow {
        #[serde(default)]
        inputs: serde_json::Map<String, serde_json::Value>,
    },
    /// Submit a turn to a registered `chat` flow (reusing `session_id` or creating a new session).
    Chat {
        prompt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default)]
        queue_if_busy: bool,
    },
}

/// Metadata and live scheduling state of a single scheduled task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScheduleInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub flow: String,
    pub expr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    pub enabled: bool,
    pub state: ScheduleState,
    pub target: ScheduleTarget,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_window_start_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_window_end_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planned_fire_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_fire_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<ScheduleDispatchStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub run_count: u64,
}

fn default_enabled() -> bool {
    true
}

/// Request body for `POST /api/v1/schedules` and `POST /api/v1/flows/{flow}/schedules`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateScheduleRequest {
    /// Target registered flow name (optional on flow-scoped routes or single-flow servers).
    #[serde(default)]
    pub flow: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    /// Fuzzy or exact schedule expression evaluated by the server.
    pub expr: String,
    /// Optional IANA timezone override (must not conflict with `tz=` in `expr`).
    #[serde(default)]
    pub timezone: Option<String>,
    /// Whether the schedule starts enabled (`true` by default; `false` creates it paused).
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Workflow inputs (valid only when targeting a `workflow` flow).
    #[serde(default)]
    pub inputs: Option<serde_json::Map<String, serde_json::Value>>,
    /// Chat prompt text (required when targeting a `chat` flow).
    #[serde(default)]
    pub prompt: Option<String>,
    /// Optional target chat session ID (omitted creates a new session per fire).
    #[serde(default)]
    pub session_id: Option<String>,
    /// Whether to queue a chat turn when the target session is busy.
    #[serde(default)]
    pub queue_if_busy: bool,
}

/// Request body for `PATCH /api/v1/schedules/{id}` and `PATCH /api/v1/flows/{flow}/schedules/{id}`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateScheduleRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub expr: Option<String>,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub inputs: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub queue_if_busy: Option<bool>,
}

/// Response body for `GET /api/v1/schedules` and `GET /api/v1/flows/{flow}/schedules`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScheduleListReply {
    pub server_time_ms: i64,
    pub schedules: Vec<ScheduleInfo>,
}

/// Response body for `DELETE /api/v1/schedules/{id}` and `DELETE /api/v1/flows/{flow}/schedules/{id}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteScheduleReply {
    pub id: String,
    pub removed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn create_schedule_request_defaults_enabled_true_and_rejects_unknown_fields() {
        let req: CreateScheduleRequest = serde_json::from_value(json!({
            "expr": "@daily 09:00..11:00"
        }))
        .unwrap();
        assert!(req.enabled);
        assert!(!req.queue_if_busy);
        assert_eq!(req.expr, "@daily 09:00..11:00");
        assert!(req.flow.is_none());

        let bad = serde_json::from_value::<CreateScheduleRequest>(json!({
            "expr": "@daily",
            "unexpected": 1
        }));
        assert!(bad.is_err());

        let bad_update = serde_json::from_value::<UpdateScheduleRequest>(json!({
            "enabled": false,
            "unexpected": 1
        }));
        assert!(bad_update.is_err());
    }

    #[test]
    fn schedule_info_round_trips_workflow_and_chat_targets() {
        let info = ScheduleInfo {
            id: "sched-1".into(),
            name: Some("Morning check".into()),
            flow: "watcher".into(),
            expr: "@daily 09:00..11:00".into(),
            timezone: Some("Asia/Shanghai".into()),
            enabled: true,
            state: ScheduleState::Active,
            target: ScheduleTarget::Workflow {
                inputs: serde_json::Map::new(),
            },
            created_at_ms: 100,
            updated_at_ms: 100,
            next_window_start_ms: Some(200),
            next_window_end_ms: Some(300),
            planned_fire_at_ms: Some(250),
            last_fire_at_ms: None,
            last_run_id: None,
            last_session_id: None,
            last_turn_id: None,
            last_status: None,
            last_error: None,
            run_count: 0,
        };
        let encoded = serde_json::to_value(&info).unwrap();
        assert_eq!(encoded["state"], "active");
        assert_eq!(encoded["target"]["kind"], "workflow");
        let decoded: ScheduleInfo = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, info);

        let chat_target = ScheduleTarget::Chat {
            prompt: "Summarize status".into(),
            session_id: Some("sess-1".into()),
            queue_if_busy: true,
        };
        let chat_json = serde_json::to_value(&chat_target).unwrap();
        assert_eq!(chat_json["kind"], "chat");
        let decoded_chat: ScheduleTarget = serde_json::from_value(chat_json).unwrap();
        assert_eq!(decoded_chat, chat_target);
    }
}
