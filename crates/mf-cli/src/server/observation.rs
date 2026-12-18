//! Bounded raw OTLP protobuf frame buffering and broadcast for remote observation.

use mf_protocol::{
    BinaryObservationFrame, ObservationFrameKind, ObservationRunInfo, ObservationStream,
    ObservationTarget,
};
use mf_tui::receiver::{OtlpFrameKind, OtlpTap};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::broadcast;

/// Default maximum buffered OTLP protobuf bytes per active or retained run (32 MiB).
pub const DEFAULT_MAX_OBSERVATION_BYTES: usize = 32 * 1024 * 1024;
const BROADCAST_CAPACITY: usize = 256;

#[derive(Clone, Debug)]
pub enum ObservationUpdate {
    Frame(BinaryObservationFrame),
    Output {
        target: ObservationTarget,
        run_id: String,
        stream: ObservationStream,
        text: String,
    },
    Finished {
        target: ObservationTarget,
        run_id: String,
        exit_code: Option<i32>,
        signal: Option<i32>,
        elapsed_ms: u64,
        capture_error: Option<String>,
    },
}

struct BufferInner {
    target: ObservationTarget,
    run_id: String,
    workflow_id: String,
    description: serde_json::Value,
    started_at_ms: i64,
    started_instant: Instant,
    finished_at_ms: Option<i64>,
    exit_code: Option<i32>,
    signal: Option<i32>,
    elapsed_ms: Option<u64>,
    capture_error: Option<String>,
    stderr_history: String,
    stdout_preview: String,
    frames: VecDeque<BinaryObservationFrame>,
    total_bytes: usize,
    max_bytes: usize,
    truncated: bool,
    last_obs_seq: u64,
}

/// Terminal summary captured once an observed run exits.
pub struct ObservationFinishedState {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub elapsed_ms: u64,
    pub capture_error: Option<String>,
}

/// Snapshot returned when a client subscribes or reconnects to an observation stream.
pub struct ObservationReplay {
    pub info: ObservationRunInfo,
    pub description: serde_json::Value,
    pub stderr: String,
    pub frames: Vec<BinaryObservationFrame>,
    pub finished: Option<ObservationFinishedState>,
}

/// Thread-safe, memory-bounded OTLP observation buffer for one workflow run or chat turn.
#[derive(Clone)]
pub struct ObservationBuffer {
    inner: Arc<Mutex<BufferInner>>,
    tx: broadcast::Sender<ObservationUpdate>,
}

impl ObservationBuffer {
    pub fn new(
        target: ObservationTarget,
        run_id: String,
        workflow_id: String,
        description: serde_json::Value,
        max_bytes: usize,
    ) -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Self {
            inner: Arc::new(Mutex::new(BufferInner {
                target,
                run_id,
                workflow_id,
                description,
                started_at_ms: unix_ms(),
                started_instant: Instant::now(),
                finished_at_ms: None,
                exit_code: None,
                signal: None,
                elapsed_ms: None,
                capture_error: None,
                stderr_history: String::new(),
                stdout_preview: String::new(),
                frames: VecDeque::new(),
                total_bytes: 0,
                max_bytes,
                truncated: false,
                last_obs_seq: 0,
            })),
            tx,
        }
    }

    /// Build a non-blocking tap callback suitable for `LoopbackReceiver::bind_with_tap`.
    pub fn tap(&self) -> OtlpTap {
        let buffer = self.clone();
        Arc::new(move |kind, bytes| {
            let wire_kind = match kind {
                OtlpFrameKind::Logs => ObservationFrameKind::Logs,
                OtlpFrameKind::Traces => ObservationFrameKind::Traces,
            };
            buffer.push_frame(wire_kind, bytes);
        })
    }

    pub fn push_frame(&self, kind: ObservationFrameKind, payload: &[u8]) {
        let frame = {
            let mut inner = self.inner.lock().expect("observation buffer lock");
            inner.last_obs_seq = inner.last_obs_seq.saturating_add(1);
            let frame = BinaryObservationFrame {
                kind,
                target: inner.target.clone(),
                run_id: inner.run_id.clone(),
                obs_seq: inner.last_obs_seq,
                payload: payload.to_vec(),
            };
            let len = frame.payload.len();
            while inner.total_bytes.saturating_add(len) > inner.max_bytes
                && let Some(evicted) = inner.frames.pop_front()
            {
                inner.total_bytes = inner.total_bytes.saturating_sub(evicted.payload.len());
                inner.truncated = true;
            }
            if len <= inner.max_bytes {
                inner.total_bytes = inner.total_bytes.saturating_add(len);
                inner.frames.push_back(frame.clone());
            } else {
                inner.truncated = true;
            }
            frame
        };
        let _ = self.tx.send(ObservationUpdate::Frame(frame));
    }

    pub fn push_output(&self, stream: ObservationStream, text: String) {
        if text.is_empty() {
            return;
        }
        let (target, run_id) = {
            let mut inner = self.inner.lock().expect("observation buffer lock");
            match stream {
                ObservationStream::Stderr => {
                    append_bounded(&mut inner.stderr_history, &text, 1024 * 1024)
                }
                ObservationStream::Stdout => {
                    append_bounded(&mut inner.stdout_preview, &text, 1024 * 1024)
                }
            }
            (inner.target.clone(), inner.run_id.clone())
        };
        let _ = self.tx.send(ObservationUpdate::Output {
            target,
            run_id,
            stream,
            text,
        });
    }

    pub fn mark_finished(
        &self,
        exit_code: Option<i32>,
        signal: Option<i32>,
        elapsed_ms: u64,
        capture_error: Option<String>,
    ) {
        let (target, run_id) = {
            let mut inner = self.inner.lock().expect("observation buffer lock");
            inner.finished_at_ms = Some(unix_ms());
            inner.exit_code = exit_code;
            inner.signal = signal;
            inner.elapsed_ms = Some(elapsed_ms);
            inner.capture_error = capture_error.clone();
            (inner.target.clone(), inner.run_id.clone())
        };
        let _ = self.tx.send(ObservationUpdate::Finished {
            target,
            run_id,
            exit_code,
            signal,
            elapsed_ms,
            capture_error,
        });
    }

    pub fn info(&self) -> ObservationRunInfo {
        let inner = self.inner.lock().expect("observation buffer lock");
        inner.info()
    }

    pub fn replay_and_subscribe(
        &self,
        after_seq: Option<u64>,
    ) -> (ObservationReplay, broadcast::Receiver<ObservationUpdate>) {
        // Subscribe before reading buffered frames so no live frame is missed in the gap.
        let rx = self.tx.subscribe();
        let inner = self.inner.lock().expect("observation buffer lock");
        let after = after_seq.unwrap_or(0);
        let frames = inner
            .frames
            .iter()
            .filter(|frame| frame.obs_seq > after)
            .cloned()
            .collect();
        let finished = inner.finished_at_ms.map(|_| ObservationFinishedState {
            exit_code: inner.exit_code,
            signal: inner.signal,
            elapsed_ms: inner
                .elapsed_ms
                .unwrap_or_else(|| inner.started_instant.elapsed().as_millis() as u64),
            capture_error: inner.capture_error.clone(),
        });
        let replay = ObservationReplay {
            info: inner.info(),
            description: inner.description.clone(),
            stderr: if after == 0 {
                inner.stderr_history.clone()
            } else {
                String::new()
            },
            frames,
            finished,
        };
        (replay, rx)
    }
}

impl BufferInner {
    fn info(&self) -> ObservationRunInfo {
        ObservationRunInfo {
            run_id: self.run_id.clone(),
            workflow_id: self.workflow_id.clone(),
            started_at_ms: self.started_at_ms,
            finished_at_ms: self.finished_at_ms,
            exit_code: self.exit_code,
            signal: self.signal,
            elapsed_ms: self
                .elapsed_ms
                .unwrap_or_else(|| self.started_instant.elapsed().as_millis() as u64),
            truncated: self.truncated,
            last_obs_seq: self.last_obs_seq,
        }
    }
}

fn append_bounded(buf: &mut String, chunk: &str, max_bytes: usize) {
    buf.push_str(chunk);
    if buf.len() > max_bytes {
        let mut start = buf.len() - max_bytes;
        while start < buf.len() && !buf.is_char_boundary(start) {
            start += 1;
        }
        buf.drain(..start);
    }
}

pub fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
