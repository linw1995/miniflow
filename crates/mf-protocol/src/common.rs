//! Shared handshake, error, reload, WebSocket, and binary OTLP observation framing types.

use crate::chat::{ChatServerInfo, SessionEventEnvelope, SessionSnapshot};
use crate::flows::FlowInfo;
use crate::schedules::ScheduleInfo;
use crate::workflow::{RunEvent, RunSummary, WorkflowServerInfo};
use serde::{Deserialize, Serialize};

/// Wire protocol version negotiated during handshake.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum UTF-8 prompt or steering payload accepted over the wire.
pub const MAX_INPUT_BYTES: usize = 256 * 1024;

/// Maximum binary observation frame payload size (matches OTLP receiver cap).
pub const MAX_OBSERVATION_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Operating mode of a hosted `mf` server instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerMode {
    Workflow,
    Chat,
    MultiFlow,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthReply {
    pub protocol_version: u32,
    pub mode: ServerMode,
}

/// Top-level server metadata returned by `GET /api/v1/server`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerInfo {
    pub protocol_version: u32,
    pub mode: ServerMode,
    pub workflow_name: String,
    pub workflow_id: String,
    /// Serialized `mf_telemetry::description::WorkflowDescription`.
    pub description: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<WorkflowServerInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat: Option<ChatServerInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flows: Option<Vec<FlowInfo>>,
}

/// Machine-readable error classification paired with a human-readable message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Unauthorized,
    Forbidden,
    NotFound,
    Conflict,
    Stale,
    Busy,
    BadRequest,
    PayloadTooLarge,
    CapacityExceeded,
    Closed,
    Internal,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorReply {
    pub code: ErrorCode,
    pub message: String,
}

/// Short-lived one-time WebSocket connection ticket for browser clients.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WsTicketReply {
    pub ticket: String,
    pub expires_in_secs: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReloadDisposition {
    Completed,
    Queued { id: Option<u64> },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReloadReply {
    pub disposition: ReloadDisposition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<Box<ServerInfo>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// Target of an execution observation subscription or binary OTLP frame.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ObservationTarget {
    Run { run_id: String },
    Session { session_id: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationFrameKind {
    Logs,
    Traces,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationStream {
    Stdout,
    Stderr,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationRunInfo {
    pub run_id: String,
    pub workflow_id: String,
    pub started_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    pub elapsed_ms: u64,
    #[serde(default)]
    pub truncated: bool,
    pub last_obs_seq: u64,
}

/// Client-to-server WebSocket control messages.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WsClientMessage {
    Hello {
        client_id: String,
        protocol_version: u32,
    },
    SubscribeRuns,
    UnsubscribeRuns,
    SubscribeSession {
        session_id: String,
        #[serde(default)]
        after_seq: Option<u64>,
    },
    UnsubscribeSession {
        session_id: String,
    },
    SubscribeObservation {
        target: ObservationTarget,
        enabled: bool,
        #[serde(default)]
        after_seq: Option<u64>,
    },
    AckReturned {
        session_id: String,
        returned_id: u64,
    },
    Ping {
        nonce: u64,
    },
}

/// Server-to-client WebSocket control and state messages.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WsServerMessage {
    Welcome {
        protocol_version: u32,
        mode: ServerMode,
        client_id: String,
    },
    GlobalEvent {
        event: GlobalEvent,
    },
    RunsSnapshot {
        runs: Vec<RunSummary>,
    },
    RunEvent {
        event: RunEvent,
    },
    SessionSnapshot {
        snapshot: Box<SessionSnapshot>,
    },
    SessionEvent {
        envelope: Box<SessionEventEnvelope>,
    },
    ObservationStarted {
        target: ObservationTarget,
        run: ObservationRunInfo,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<serde_json::Value>,
    },
    ObservationOutput {
        target: ObservationTarget,
        run_id: String,
        stream: ObservationStream,
        text: String,
    },
    ObservationFinished {
        target: ObservationTarget,
        run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<i32>,
        elapsed_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capture_error: Option<String>,
    },
    Error(ErrorReply),
    Pong {
        nonce: u64,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GlobalEvent {
    WorkflowReloaded {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        flow: Option<String>,
        server: Box<ServerInfo>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        warning: Option<String>,
    },
    ModelSelected {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        flow: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_window: Option<u64>,
        automatic: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        warning: Option<String>,
    },
    ContextWindowUpdated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        flow: Option<String>,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_window: Option<u64>,
    },
    FlowRegistered {
        flow: Box<FlowInfo>,
    },
    FlowUnregistered {
        name: String,
    },
    FlowReloaded {
        flow: Box<FlowInfo>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        warning: Option<String>,
    },
    ScheduleCreated {
        schedule: Box<ScheduleInfo>,
    },
    ScheduleUpdated {
        schedule: Box<ScheduleInfo>,
    },
    ScheduleDeleted {
        id: String,
        flow: String,
    },
    SessionDeleted {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        flow: Option<String>,
    },
}

/// Decoded binary WebSocket frame carrying a raw OTLP protobuf export request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinaryObservationFrame {
    pub kind: ObservationFrameKind,
    pub target: ObservationTarget,
    pub run_id: String,
    pub obs_seq: u64,
    pub payload: Vec<u8>,
}

const FRAME_VERSION: u8 = 1;
const KIND_LOGS: u8 = 1;
const KIND_TRACES: u8 = 2;
const TARGET_RUN: u8 = 1;
const TARGET_SESSION: u8 = 2;

/// Encode a raw OTLP protobuf frame into the compact WebSocket binary wire layout:
/// `[version: u8 | kind: u8 | target_tag: u8 | obs_seq: u64 BE | target_len: u16 BE | target_utf8 | run_len: u16 BE | run_utf8 | payload]`
pub fn encode_observation_frame(frame: &BinaryObservationFrame) -> Result<Vec<u8>, &'static str> {
    let (target_tag, target_str) = match &frame.target {
        ObservationTarget::Run { run_id } => (TARGET_RUN, run_id.as_str()),
        ObservationTarget::Session { session_id } => (TARGET_SESSION, session_id.as_str()),
    };
    let target_len = u16::try_from(target_str.len()).map_err(|_| "target ID too long")?;
    let run_len = u16::try_from(frame.run_id.len()).map_err(|_| "run ID too long")?;
    if frame.payload.len() > crate::MAX_OBSERVATION_FRAME_BYTES {
        return Err("observation payload exceeds size limit");
    }
    let kind_byte = match frame.kind {
        ObservationFrameKind::Logs => KIND_LOGS,
        ObservationFrameKind::Traces => KIND_TRACES,
    };
    let mut out = Vec::with_capacity(
        1 + 1 + 1 + 8 + 2 + target_str.len() + 2 + frame.run_id.len() + frame.payload.len(),
    );
    out.push(FRAME_VERSION);
    out.push(kind_byte);
    out.push(target_tag);
    out.extend_from_slice(&frame.obs_seq.to_be_bytes());
    out.extend_from_slice(&target_len.to_be_bytes());
    out.extend_from_slice(target_str.as_bytes());
    out.extend_from_slice(&run_len.to_be_bytes());
    out.extend_from_slice(frame.run_id.as_bytes());
    out.extend_from_slice(&frame.payload);
    Ok(out)
}

/// Decode a compact WebSocket binary observation frame.
pub fn decode_observation_frame(bytes: &[u8]) -> Result<BinaryObservationFrame, &'static str> {
    if bytes.len() < 15 {
        return Err("truncated observation frame header");
    }
    if bytes[0] != FRAME_VERSION {
        return Err("unsupported observation frame version");
    }
    let kind = match bytes[1] {
        KIND_LOGS => ObservationFrameKind::Logs,
        KIND_TRACES => ObservationFrameKind::Traces,
        _ => return Err("unknown observation frame kind"),
    };
    let target_tag = bytes[2];
    let obs_seq = u64::from_be_bytes(bytes[3..11].try_into().unwrap());
    let target_len = u16::from_be_bytes(bytes[11..13].try_into().unwrap()) as usize;
    let target_end = 13usize
        .checked_add(target_len)
        .ok_or("observation frame length overflow")?;
    if bytes.len() < target_end + 2 {
        return Err("truncated observation target");
    }
    let target_str =
        std::str::from_utf8(&bytes[13..target_end]).map_err(|_| "invalid UTF-8 target ID")?;
    let target = match target_tag {
        TARGET_RUN => ObservationTarget::Run {
            run_id: target_str.to_owned(),
        },
        TARGET_SESSION => ObservationTarget::Session {
            session_id: target_str.to_owned(),
        },
        _ => return Err("unknown observation target tag"),
    };
    let run_len =
        u16::from_be_bytes(bytes[target_end..target_end + 2].try_into().unwrap()) as usize;
    let run_start = target_end + 2;
    let run_end = run_start
        .checked_add(run_len)
        .ok_or("observation run ID overflow")?;
    if bytes.len() < run_end {
        return Err("truncated observation run ID");
    }
    let run_id = std::str::from_utf8(&bytes[run_start..run_end])
        .map_err(|_| "invalid UTF-8 run ID")?
        .to_owned();
    let payload = bytes[run_end..].to_vec();
    if payload.len() > crate::MAX_OBSERVATION_FRAME_BYTES {
        return Err("observation payload exceeds size limit");
    }
    Ok(BinaryObservationFrame {
        kind,
        target,
        run_id,
        obs_seq,
        payload,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_observation_frame_round_trips_for_run_and_session() {
        for (kind, target) in [
            (
                ObservationFrameKind::Logs,
                ObservationTarget::Run {
                    run_id: "run-123".into(),
                },
            ),
            (
                ObservationFrameKind::Traces,
                ObservationTarget::Session {
                    session_id: "sess-abc".into(),
                },
            ),
        ] {
            let frame = BinaryObservationFrame {
                kind,
                target,
                run_id: "run-123".into(),
                obs_seq: 42,
                payload: vec![1, 2, 3, 250, 0, 99],
            };
            let encoded = encode_observation_frame(&frame).unwrap();
            let decoded = decode_observation_frame(&encoded).unwrap();
            assert_eq!(decoded, frame);
        }
    }

    #[test]
    fn binary_observation_frame_rejects_corrupt_headers() {
        assert!(decode_observation_frame(&[]).is_err());
        assert!(
            decode_observation_frame(&[2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 1, b'a', 0, 0]).is_err()
        );
        assert!(
            decode_observation_frame(&[1, 9, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 1, b'a', 0, 0]).is_err()
        );
        assert!(
            decode_observation_frame(&[1, 1, 9, 0, 0, 0, 0, 0, 0, 0, 1, 0, 1, b'a', 0, 0]).is_err()
        );
    }

    #[test]
    fn encode_observation_frame_rejects_oversized_fields() {
        let too_long = "x".repeat(usize::from(u16::MAX) + 1);
        let long_target = BinaryObservationFrame {
            kind: ObservationFrameKind::Logs,
            target: ObservationTarget::Run {
                run_id: too_long.clone(),
            },
            run_id: "r1".into(),
            obs_seq: 1,
            payload: vec![],
        };
        assert_eq!(
            encode_observation_frame(&long_target),
            Err("target ID too long")
        );

        let long_run = BinaryObservationFrame {
            kind: ObservationFrameKind::Traces,
            target: ObservationTarget::Session {
                session_id: "s1".into(),
            },
            run_id: too_long,
            obs_seq: 1,
            payload: vec![],
        };
        assert_eq!(encode_observation_frame(&long_run), Err("run ID too long"));

        let huge_payload = BinaryObservationFrame {
            kind: ObservationFrameKind::Logs,
            target: ObservationTarget::Run {
                run_id: "r1".into(),
            },
            run_id: "r1".into(),
            obs_seq: 1,
            payload: vec![0u8; MAX_OBSERVATION_FRAME_BYTES + 1],
        };
        assert_eq!(
            encode_observation_frame(&huge_payload),
            Err("observation payload exceeds size limit")
        );
    }

    #[test]
    fn decode_observation_frame_rejects_truncated_invalid_utf8_and_oversized_payload() {
        assert_eq!(
            decode_observation_frame(&[1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 10, b'a', 0, 0]),
            Err("truncated observation target")
        );
        assert_eq!(
            decode_observation_frame(&[1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 2, 0xff, 0xfe, 0, 0]),
            Err("invalid UTF-8 target ID")
        );
        assert_eq!(
            decode_observation_frame(&[1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 1, b'a', 0, 10, b'r']),
            Err("truncated observation run ID")
        );
        assert_eq!(
            decode_observation_frame(&[
                1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 1, b'a', 0, 2, 0xff, 0xfe
            ]),
            Err("invalid UTF-8 run ID")
        );

        let mut oversized = vec![1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 1, b'a', 0, 1, b'r'];
        oversized.resize(oversized.len() + MAX_OBSERVATION_FRAME_BYTES + 1, 0);
        assert_eq!(
            decode_observation_frame(&oversized),
            Err("observation payload exceeds size limit")
        );
    }

    #[test]
    fn schedule_global_events_round_trip_json() {
        use crate::schedules::{ScheduleState, ScheduleTarget};

        let schedule = ScheduleInfo {
            id: "sched-1".into(),
            name: Some("Hourly check".into()),
            flow: "watcher".into(),
            expr: "@hourly".into(),
            timezone: Some("UTC".into()),
            enabled: true,
            state: ScheduleState::Active,
            target: ScheduleTarget::Workflow {
                inputs: serde_json::Map::new(),
            },
            created_at_ms: 100,
            updated_at_ms: 100,
            next_window_start_ms: Some(200),
            next_window_end_ms: Some(200),
            planned_fire_at_ms: Some(200),
            last_fire_at_ms: None,
            last_run_id: None,
            last_session_id: None,
            last_turn_id: None,
            last_status: None,
            last_error: None,
            run_count: 0,
        };
        for event in [
            GlobalEvent::ScheduleCreated {
                schedule: Box::new(schedule.clone()),
            },
            GlobalEvent::ScheduleUpdated {
                schedule: Box::new(schedule),
            },
            GlobalEvent::ScheduleDeleted {
                id: "sched-1".into(),
                flow: "watcher".into(),
            },
        ] {
            let msg = WsServerMessage::GlobalEvent { event };
            let encoded = serde_json::to_string(&msg).unwrap();
            let decoded: WsServerMessage = serde_json::from_str(&encoded).unwrap();
            assert!(matches!(decoded, WsServerMessage::GlobalEvent { .. }));
        }
    }
}
