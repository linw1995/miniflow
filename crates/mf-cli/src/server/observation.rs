//! Bounded raw OTLP protobuf frame buffering and broadcast for remote observation.

use crate::server::observation_store::{ObservationStore, PersistedReplayData};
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
    store: Option<Arc<ObservationStore>>,
}

impl ObservationBuffer {
    pub fn new(
        target: ObservationTarget,
        run_id: String,
        workflow_id: String,
        description: serde_json::Value,
        max_bytes: usize,
    ) -> Self {
        Self::new_with_store(target, run_id, workflow_id, description, max_bytes, None)
    }

    pub fn new_with_store(
        target: ObservationTarget,
        run_id: String,
        workflow_id: String,
        description: serde_json::Value,
        max_bytes: usize,
        store: Option<Arc<ObservationStore>>,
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
            store,
        }
    }

    /// Reconstruct a read-only observation buffer from SQLite-persisted frames for replay.
    pub fn from_persisted(data: PersistedReplayData, max_bytes: usize) -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        let total_bytes: usize = data.frames.iter().map(|frame| frame.payload.len()).sum();
        Self {
            inner: Arc::new(Mutex::new(BufferInner {
                target: data.target,
                run_id: data.run_id,
                workflow_id: data.workflow_id,
                description: data.description,
                started_at_ms: data.started_at_ms,
                started_instant: Instant::now(),
                finished_at_ms: Some(data.finished_at_ms.unwrap_or(data.started_at_ms)),
                exit_code: data.exit_code,
                signal: data.signal,
                elapsed_ms: Some(data.elapsed_ms),
                capture_error: data.capture_error,
                stderr_history: data.stderr,
                stdout_preview: String::new(),
                frames: data.frames.into(),
                total_bytes,
                max_bytes: max_bytes.max(total_bytes),
                truncated: data.truncated,
                last_obs_seq: data.last_obs_seq,
            })),
            tx,
            store: None,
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
        let (frame, truncated) = {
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
            (frame, inner.truncated)
        };
        if let Some(store) = &self.store {
            let _ = store.record_frame(&frame, truncated);
        }
        let _ = self.tx.send(ObservationUpdate::Frame(frame));
    }

    pub fn push_output(&self, stream: ObservationStream, text: String) {
        if text.is_empty() {
            return;
        }
        let (target, run_id) = {
            let mut inner = self.inner.lock().expect("observation buffer lock");
            match stream {
                ObservationStream::Stderr => inner.stderr_history.push_str(&text),
                ObservationStream::Stdout => inner.stdout_preview.push_str(&text),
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

    pub fn stats(&self) -> (bool, u64) {
        let inner = self.inner.lock().expect("observation buffer lock");
        (inner.truncated, inner.last_obs_seq)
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

pub fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_evicts_oldest_frames_and_marks_oversized_frames_truncated() {
        let buffer = ObservationBuffer::new(
            ObservationTarget::Run {
                run_id: "run-1".into(),
            },
            "run-1".into(),
            "wf-1".into(),
            serde_json::json!({ "workflow_id": "wf-1" }),
            10,
        );
        let (initial, mut rx) = buffer.replay_and_subscribe(None);
        assert!(initial.frames.is_empty());
        assert!(initial.stderr.is_empty());
        assert!(initial.finished.is_none());
        assert!(!initial.info.truncated);
        assert_eq!(initial.info.last_obs_seq, 0);

        let tap = buffer.tap();
        tap(OtlpFrameKind::Logs, b"123456");
        tap(OtlpFrameKind::Traces, b"abcdef");

        let (replay, _) = buffer.replay_and_subscribe(None);
        assert!(replay.info.truncated);
        assert_eq!(replay.info.last_obs_seq, 2);
        assert_eq!(replay.frames.len(), 1);
        assert_eq!(replay.frames[0].obs_seq, 2);
        assert_eq!(replay.frames[0].kind, ObservationFrameKind::Traces);
        assert_eq!(replay.frames[0].payload, b"abcdef");

        // Oversized frame evicts existing frames and is broadcast without being retained.
        buffer.push_frame(ObservationFrameKind::Logs, b"0123456789abcdef");
        let (after_oversized, _) = buffer.replay_and_subscribe(None);
        assert!(after_oversized.info.truncated);
        assert_eq!(after_oversized.info.last_obs_seq, 3);
        assert!(after_oversized.frames.is_empty());

        let mut received_seqs = Vec::new();
        while let Ok(update) = rx.try_recv() {
            if let ObservationUpdate::Frame(frame) = update {
                received_seqs.push(frame.obs_seq);
            }
        }
        assert_eq!(received_seqs, [1, 2, 3]);
    }

    #[test]
    fn output_and_finish_replay_respect_after_seq() {
        let buffer = ObservationBuffer::new(
            ObservationTarget::Session {
                session_id: "sess-1".into(),
            },
            "run-2".into(),
            "wf-2".into(),
            serde_json::json!({ "workflow_id": "wf-2" }),
            1024,
        );
        let (_, mut rx) = buffer.replay_and_subscribe(None);

        // Empty output is ignored without broadcasting.
        buffer.push_output(ObservationStream::Stderr, String::new());
        assert!(rx.try_recv().is_err());

        buffer.push_output(ObservationStream::Stderr, "warn\n".into());
        buffer.push_output(ObservationStream::Stdout, "hello\n".into());
        buffer.push_frame(ObservationFrameKind::Logs, b"one");
        buffer.push_frame(ObservationFrameKind::Traces, b"two");
        buffer.mark_finished(Some(0), None, 42, Some("cap".into()));

        let info = buffer.info();
        assert_eq!(info.exit_code, Some(0));
        assert_eq!(info.elapsed_ms, 42);
        assert!(info.finished_at_ms.is_some());

        let (full, _) = buffer.replay_and_subscribe(None);
        assert_eq!(full.stderr, "warn\n");
        assert_eq!(full.frames.len(), 2);
        let finished = full.finished.expect("finished summary");
        assert_eq!(finished.exit_code, Some(0));
        assert_eq!(finished.signal, None);
        assert_eq!(finished.elapsed_ms, 42);
        assert_eq!(finished.capture_error.as_deref(), Some("cap"));

        let (resumed, _) = buffer.replay_and_subscribe(Some(1));
        assert!(resumed.stderr.is_empty());
        assert_eq!(resumed.frames.len(), 1);
        assert_eq!(resumed.frames[0].obs_seq, 2);

        assert!(matches!(
            rx.try_recv().unwrap(),
            ObservationUpdate::Output {
                stream: ObservationStream::Stderr,
                text,
                ..
            } if text == "warn\n"
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ObservationUpdate::Output {
                stream: ObservationStream::Stdout,
                text,
                ..
            } if text == "hello\n"
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ObservationUpdate::Frame(frame) if frame.obs_seq == 1
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ObservationUpdate::Frame(frame) if frame.obs_seq == 2
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            ObservationUpdate::Finished {
                exit_code: Some(0),
                elapsed_ms: 42,
                ..
            }
        ));
    }

    #[test]
    fn persists_frames_to_store_and_reconstructs_buffer_from_persisted_data() {
        use crate::server::observation_store::{FinishedObservationRun, StartedObservationRun};
        use mf_protocol::workflow::RunState;

        let dir = tempfile::tempdir().unwrap();
        let store = ObservationStore::open(&dir.path().join("obs.sqlite"), 10).unwrap();
        store
            .record_run_started(&StartedObservationRun {
                run_id: "run-p1".into(),
                target: ObservationTarget::Run {
                    run_id: "run-p1".into(),
                },
                flow: Some("demo".into()),
                workflow_id: "wf-p1".into(),
                description: serde_json::json!({ "workflow_id": "wf-p1" }),
                started_at_ms: 1000,
                inputs: vec![],
            })
            .unwrap();

        let buffer = ObservationBuffer::new_with_store(
            ObservationTarget::Run {
                run_id: "run-p1".into(),
            },
            "run-p1".into(),
            "wf-p1".into(),
            serde_json::json!({ "workflow_id": "wf-p1" }),
            1024,
            Some(Arc::clone(&store)),
        );
        buffer.push_frame(ObservationFrameKind::Logs, b"frame-1");
        assert_eq!(buffer.stats(), (false, 1));
        store
            .record_run_finished(&FinishedObservationRun {
                run_id: "run-p1".into(),
                state: RunState::Succeeded,
                finished_at_ms: 1050,
                elapsed_ms: 50,
                exit_code: Some(0),
                signal: None,
                stdout: "ok".into(),
                stderr: "diag".into(),
                error: None,
                capture_error: None,
                truncated: false,
                last_obs_seq: 1,
            })
            .unwrap();

        let persisted = store.load_replay_data("run-p1").unwrap().unwrap();
        let restored = ObservationBuffer::from_persisted(persisted, 1024);
        let (replay, _) = restored.replay_and_subscribe(None);
        assert_eq!(replay.frames.len(), 1);
        assert_eq!(replay.frames[0].payload, b"frame-1");
        assert_eq!(replay.stderr, "diag");
        assert_eq!(replay.finished.unwrap().exit_code, Some(0));
    }
}
