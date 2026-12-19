//! SQLite WAL persistence for workflow run history, raw OTLP frames, and indexed spans/logs.

use crate::server::observation::unix_ms;
use diesel::{
    Connection, QueryableByName, RunQueryDsl, SqliteConnection,
    connection::SimpleConnection,
    sql_query,
    sql_types::{BigInt, Binary, Integer, Nullable as SqlNullable, Text},
};
use mf_protocol::{
    BinaryObservationFrame, ObservationFrameKind, ObservationTarget,
    workflow::{ConfiguredPort, LogRecord, RunOutputReply, RunState, RunSummary, SpanRecord},
};
use opentelemetry_proto::tonic::{
    collector::{logs::v1::ExportLogsServiceRequest, trace::v1::ExportTraceServiceRequest},
    common::v1::{AnyValue, KeyValue, any_value},
};
use prost::Message;
use snafu::{ResultExt, Snafu};
use std::{
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// Default maximum number of completed runs retained in `observations.sqlite`.
pub const DEFAULT_MAX_RETAINED_STORE_RUNS: usize = 500;

const SCHEMA_SQL: &str = r#"
PRAGMA busy_timeout = 5000;
PRAGMA foreign_keys = ON;
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;

CREATE TABLE IF NOT EXISTS observation_runs (
    run_id           TEXT PRIMARY KEY NOT NULL,
    target_kind      TEXT NOT NULL,
    target_id        TEXT NOT NULL,
    flow             TEXT,
    workflow_id      TEXT NOT NULL,
    description_json TEXT NOT NULL,
    state            TEXT NOT NULL,
    started_at_ms    INTEGER NOT NULL,
    finished_at_ms   INTEGER,
    elapsed_ms       INTEGER NOT NULL DEFAULT 0,
    exit_code        INTEGER,
    signal           INTEGER,
    inputs_json      TEXT NOT NULL DEFAULT '[]',
    stdout           TEXT NOT NULL DEFAULT '',
    stderr           TEXT NOT NULL DEFAULT '',
    error            TEXT,
    capture_error    TEXT,
    truncated        INTEGER NOT NULL DEFAULT 0,
    last_obs_seq     INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_obs_runs_started ON observation_runs(started_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_obs_runs_flow ON observation_runs(flow, started_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_obs_runs_target ON observation_runs(target_kind, target_id, started_at_ms DESC);

CREATE TABLE IF NOT EXISTS observation_frames (
    run_id         TEXT NOT NULL REFERENCES observation_runs(run_id) ON DELETE CASCADE,
    obs_seq        INTEGER NOT NULL,
    kind           TEXT NOT NULL,
    payload        BLOB NOT NULL,
    recorded_at_ms INTEGER NOT NULL,
    PRIMARY KEY (run_id, obs_seq)
);

CREATE TABLE IF NOT EXISTS observation_spans (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id             TEXT NOT NULL REFERENCES observation_runs(run_id) ON DELETE CASCADE,
    obs_seq            INTEGER NOT NULL,
    trace_id           TEXT NOT NULL,
    span_id            TEXT NOT NULL,
    parent_span_id     TEXT,
    name               TEXT NOT NULL,
    kind               INTEGER NOT NULL,
    start_time_unix_ns INTEGER NOT NULL,
    end_time_unix_ns   INTEGER NOT NULL,
    duration_ns        INTEGER NOT NULL,
    status_code        INTEGER NOT NULL,
    status_message     TEXT,
    attributes_json    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_obs_spans_run ON observation_spans(run_id, start_time_unix_ns);
CREATE INDEX IF NOT EXISTS idx_obs_spans_trace ON observation_spans(trace_id);
CREATE INDEX IF NOT EXISTS idx_obs_spans_name ON observation_spans(name);

CREATE TABLE IF NOT EXISTS observation_logs (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id          TEXT NOT NULL REFERENCES observation_runs(run_id) ON DELETE CASCADE,
    obs_seq         INTEGER NOT NULL,
    trace_id        TEXT,
    span_id         TEXT,
    time_unix_ns    INTEGER NOT NULL,
    severity_number INTEGER NOT NULL,
    severity_text   TEXT,
    body_json       TEXT,
    attributes_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_obs_logs_run ON observation_logs(run_id, time_unix_ns);
CREATE INDEX IF NOT EXISTS idx_obs_logs_trace ON observation_logs(trace_id);
"#;

#[derive(Debug, Snafu)]
pub enum ObservationStoreError {
    #[snafu(display("could not prepare observation database {path:?}: {source}"))]
    Io { path: PathBuf, source: io::Error },
    #[snafu(display("could not open observation database {path:?}: {source}"))]
    Connect {
        path: PathBuf,
        source: diesel::ConnectionError,
    },
    #[snafu(transparent)]
    Query { source: diesel::result::Error },
    #[snafu(display("could not encode or decode observation store JSON: {source}"))]
    Json { source: serde_json::Error },
}

/// Metadata recorded when a workflow run or chat turn starts.
pub struct StartedObservationRun {
    pub run_id: String,
    pub target: ObservationTarget,
    pub flow: Option<String>,
    pub workflow_id: String,
    pub description: serde_json::Value,
    pub started_at_ms: i64,
    pub inputs: Vec<ConfiguredPort>,
}

/// Terminal state recorded when a workflow run or chat turn finishes.
pub struct FinishedObservationRun {
    pub run_id: String,
    pub state: RunState,
    pub finished_at_ms: i64,
    pub elapsed_ms: u64,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub error: Option<String>,
    pub capture_error: Option<String>,
    pub truncated: bool,
    pub last_obs_seq: u64,
}

/// Complete persisted replay payload for reconstructing an `ObservationBuffer`.
pub struct PersistedReplayData {
    pub target: ObservationTarget,
    pub run_id: String,
    pub workflow_id: String,
    pub description: serde_json::Value,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub elapsed_ms: u64,
    pub stderr: String,
    pub capture_error: Option<String>,
    pub truncated: bool,
    pub last_obs_seq: u64,
    pub frames: Vec<BinaryObservationFrame>,
}

/// Thread-safe SQLite store persisting run history, raw OTLP frames, and indexed spans/logs.
pub struct ObservationStore {
    conn: Mutex<SqliteConnection>,
    max_retained_runs: usize,
}

impl std::fmt::Debug for ObservationStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObservationStore")
            .field("max_retained_runs", &self.max_retained_runs)
            .finish()
    }
}

impl ObservationStore {
    pub fn max_retained_runs(&self) -> usize {
        self.max_retained_runs
    }
    pub fn open(path: &Path, max_retained_runs: usize) -> Result<Arc<Self>, ObservationStoreError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).context(IoSnafu {
                path: parent.to_path_buf(),
            })?;
        }
        let location = path.to_string_lossy();
        let mut conn = SqliteConnection::establish(&location).context(ConnectSnafu {
            path: path.to_path_buf(),
        })?;
        if path.exists() {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).context(IoSnafu {
                path: path.to_path_buf(),
            })?;
        }
        conn.batch_execute(SCHEMA_SQL)?;

        // Reconcile any runs left active by a previous unclean shutdown.
        let now = unix_ms();
        sql_query(
            "UPDATE observation_runs
             SET state = 'cancelled',
                 finished_at_ms = COALESCE(finished_at_ms, ?1),
                 error = COALESCE(error, 'server restarted while run was active')
             WHERE state = 'running'",
        )
        .bind::<BigInt, _>(now)
        .execute(&mut conn)?;

        Ok(Arc::new(Self {
            conn: Mutex::new(conn),
            max_retained_runs: max_retained_runs.max(1),
        }))
    }

    pub fn record_run_started(
        &self,
        run: &StartedObservationRun,
    ) -> Result<(), ObservationStoreError> {
        let (target_kind, target_id) = target_columns(&run.target);
        let description_json = serde_json::to_string(&run.description).context(JsonSnafu)?;
        let inputs_json = serde_json::to_string(&run.inputs).context(JsonSnafu)?;
        let mut conn = self.conn.lock().expect("observation store lock");
        sql_query(
            "INSERT OR REPLACE INTO observation_runs (
                run_id, target_kind, target_id, flow, workflow_id, description_json,
                state, started_at_ms, inputs_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'running', ?7, ?8)",
        )
        .bind::<Text, _>(&run.run_id)
        .bind::<Text, _>(target_kind)
        .bind::<Text, _>(target_id)
        .bind::<SqlNullable<Text>, _>(run.flow.as_deref())
        .bind::<Text, _>(&run.workflow_id)
        .bind::<Text, _>(&description_json)
        .bind::<BigInt, _>(run.started_at_ms)
        .bind::<Text, _>(&inputs_json)
        .execute(&mut *conn)?;
        Ok(())
    }

    pub fn record_run_finished(
        &self,
        finished: &FinishedObservationRun,
    ) -> Result<(), ObservationStoreError> {
        let mut conn = self.conn.lock().expect("observation store lock");
        conn.transaction::<(), ObservationStoreError, _>(|conn| {
            sql_query(
                "UPDATE observation_runs
                 SET state = ?1,
                     finished_at_ms = ?2,
                     elapsed_ms = ?3,
                     exit_code = ?4,
                     signal = ?5,
                     stdout = ?6,
                     stderr = ?7,
                     error = ?8,
                     capture_error = ?9,
                     truncated = MAX(truncated, ?10),
                     last_obs_seq = MAX(last_obs_seq, ?11)
                 WHERE run_id = ?12",
            )
            .bind::<Text, _>(run_state_to_str(finished.state))
            .bind::<BigInt, _>(finished.finished_at_ms)
            .bind::<BigInt, _>(finished.elapsed_ms as i64)
            .bind::<SqlNullable<Integer>, _>(finished.exit_code)
            .bind::<SqlNullable<Integer>, _>(finished.signal)
            .bind::<Text, _>(&finished.stdout)
            .bind::<Text, _>(&finished.stderr)
            .bind::<SqlNullable<Text>, _>(finished.error.as_deref())
            .bind::<SqlNullable<Text>, _>(finished.capture_error.as_deref())
            .bind::<Integer, _>(i32::from(finished.truncated))
            .bind::<BigInt, _>(finished.last_obs_seq as i64)
            .bind::<Text, _>(&finished.run_id)
            .execute(conn)?;

            prune_retained_runs(conn, self.max_retained_runs)?;
            Ok(())
        })
    }

    /// Persist a raw OTLP frame (Layer 1) and index its decoded spans or logs (Layer 2).
    pub fn record_frame(
        &self,
        frame: &BinaryObservationFrame,
        truncated: bool,
    ) -> Result<(), ObservationStoreError> {
        let now = unix_ms();
        let kind_str = frame_kind_to_str(frame.kind);
        let spans = if frame.kind == ObservationFrameKind::Traces {
            decode_spans(&frame.run_id, frame.obs_seq, &frame.payload)
        } else {
            Vec::new()
        };
        let logs = if frame.kind == ObservationFrameKind::Logs {
            decode_logs(&frame.run_id, frame.obs_seq, &frame.payload)
        } else {
            Vec::new()
        };

        let mut conn = self.conn.lock().expect("observation store lock");
        conn.transaction::<(), ObservationStoreError, _>(|conn| {
            sql_query(
                "INSERT OR REPLACE INTO observation_frames
                 (run_id, obs_seq, kind, payload, recorded_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .bind::<Text, _>(&frame.run_id)
            .bind::<BigInt, _>(frame.obs_seq as i64)
            .bind::<Text, _>(kind_str)
            .bind::<Binary, _>(frame.payload.as_slice())
            .bind::<BigInt, _>(now)
            .execute(conn)?;

            sql_query(
                "UPDATE observation_runs
                 SET last_obs_seq = MAX(last_obs_seq, ?1),
                     truncated = MAX(truncated, ?2)
                 WHERE run_id = ?3",
            )
            .bind::<BigInt, _>(frame.obs_seq as i64)
            .bind::<Integer, _>(i32::from(truncated))
            .bind::<Text, _>(&frame.run_id)
            .execute(conn)?;

            for span in &spans {
                let attrs = serde_json::to_string(&span.attributes).context(JsonSnafu)?;
                sql_query(
                    "INSERT INTO observation_spans (
                        run_id, obs_seq, trace_id, span_id, parent_span_id,
                        name, kind, start_time_unix_ns, end_time_unix_ns, duration_ns,
                        status_code, status_message, attributes_json
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                )
                .bind::<Text, _>(&span.run_id)
                .bind::<BigInt, _>(span.obs_seq as i64)
                .bind::<Text, _>(&span.trace_id)
                .bind::<Text, _>(&span.span_id)
                .bind::<SqlNullable<Text>, _>(span.parent_span_id.as_deref())
                .bind::<Text, _>(&span.name)
                .bind::<Integer, _>(span.kind)
                .bind::<BigInt, _>(span.start_time_unix_ns)
                .bind::<BigInt, _>(span.end_time_unix_ns)
                .bind::<BigInt, _>(span.duration_ns)
                .bind::<Integer, _>(span.status_code)
                .bind::<SqlNullable<Text>, _>(span.status_message.as_deref())
                .bind::<Text, _>(&attrs)
                .execute(conn)?;
            }

            for log in &logs {
                let body_json = log
                    .body
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()
                    .context(JsonSnafu)?;
                let attrs = serde_json::to_string(&log.attributes).context(JsonSnafu)?;
                sql_query(
                    "INSERT INTO observation_logs (
                        run_id, obs_seq, trace_id, span_id, time_unix_ns,
                        severity_number, severity_text, body_json, attributes_json
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                )
                .bind::<Text, _>(&log.run_id)
                .bind::<BigInt, _>(log.obs_seq as i64)
                .bind::<SqlNullable<Text>, _>(log.trace_id.as_deref())
                .bind::<SqlNullable<Text>, _>(log.span_id.as_deref())
                .bind::<BigInt, _>(log.time_unix_ns)
                .bind::<Integer, _>(log.severity_number)
                .bind::<SqlNullable<Text>, _>(log.severity_text.as_deref())
                .bind::<SqlNullable<Text>, _>(body_json.as_deref())
                .bind::<Text, _>(&attrs)
                .execute(conn)?;
            }

            Ok(())
        })
    }

    pub fn list_workflow_runs(
        &self,
        flow: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RunSummary>, ObservationStoreError> {
        let mut conn = self.conn.lock().expect("observation store lock");
        let rows: Vec<RunSummaryRow> = match flow {
            Some(flow) => sql_query(
                "SELECT run_id, flow, workflow_id, state, started_at_ms, finished_at_ms,
                        elapsed_ms, exit_code, signal, inputs_json, error, capture_error
                 FROM observation_runs
                 WHERE target_kind = 'run' AND flow = ?1
                 ORDER BY started_at_ms DESC, run_id ASC
                 LIMIT ?2",
            )
            .bind::<Text, _>(flow)
            .bind::<BigInt, _>(limit as i64)
            .load(&mut *conn)?,
            None => sql_query(
                "SELECT run_id, flow, workflow_id, state, started_at_ms, finished_at_ms,
                        elapsed_ms, exit_code, signal, inputs_json, error, capture_error
                 FROM observation_runs
                 WHERE target_kind = 'run'
                 ORDER BY started_at_ms DESC, run_id ASC
                 LIMIT ?1",
            )
            .bind::<BigInt, _>(limit as i64)
            .load(&mut *conn)?,
        };
        rows.into_iter().map(RunSummaryRow::into_summary).collect()
    }

    pub fn get_workflow_run(
        &self,
        run_id: &str,
        flow: Option<&str>,
    ) -> Result<Option<RunSummary>, ObservationStoreError> {
        let mut conn = self.conn.lock().expect("observation store lock");
        let rows: Vec<RunSummaryRow> = match flow {
            Some(flow) => sql_query(
                "SELECT run_id, flow, workflow_id, state, started_at_ms, finished_at_ms,
                        elapsed_ms, exit_code, signal, inputs_json, error, capture_error
                 FROM observation_runs
                 WHERE target_kind = 'run' AND run_id = ?1 AND flow = ?2",
            )
            .bind::<Text, _>(run_id)
            .bind::<Text, _>(flow)
            .load(&mut *conn)?,
            None => sql_query(
                "SELECT run_id, flow, workflow_id, state, started_at_ms, finished_at_ms,
                        elapsed_ms, exit_code, signal, inputs_json, error, capture_error
                 FROM observation_runs
                 WHERE target_kind = 'run' AND run_id = ?1",
            )
            .bind::<Text, _>(run_id)
            .load(&mut *conn)?,
        };
        rows.into_iter()
            .next()
            .map(RunSummaryRow::into_summary)
            .transpose()
    }

    pub fn get_workflow_run_output(
        &self,
        run_id: &str,
        flow: Option<&str>,
    ) -> Result<Option<RunOutputReply>, ObservationStoreError> {
        let mut conn = self.conn.lock().expect("observation store lock");
        let rows: Vec<RunOutputRow> = match flow {
            Some(flow) => sql_query(
                "SELECT run_id, stdout, stderr, capture_error
                 FROM observation_runs
                 WHERE target_kind = 'run' AND run_id = ?1 AND flow = ?2",
            )
            .bind::<Text, _>(run_id)
            .bind::<Text, _>(flow)
            .load(&mut *conn)?,
            None => sql_query(
                "SELECT run_id, stdout, stderr, capture_error
                 FROM observation_runs
                 WHERE target_kind = 'run' AND run_id = ?1",
            )
            .bind::<Text, _>(run_id)
            .load(&mut *conn)?,
        };
        Ok(rows.into_iter().next().map(|row| RunOutputReply {
            run_id: row.run_id,
            stdout: row.stdout,
            stderr: row.stderr,
            capture_error: row.capture_error,
        }))
    }

    pub fn load_replay_data(
        &self,
        run_id: &str,
    ) -> Result<Option<PersistedReplayData>, ObservationStoreError> {
        let mut conn = self.conn.lock().expect("observation store lock");
        let Some(meta) = sql_query(
            "SELECT run_id, target_kind, target_id, workflow_id, description_json,
                    started_at_ms, finished_at_ms, elapsed_ms, exit_code, signal,
                    stderr, capture_error, truncated, last_obs_seq
             FROM observation_runs
             WHERE run_id = ?1",
        )
        .bind::<Text, _>(run_id)
        .load::<ReplayMetaRow>(&mut *conn)?
        .into_iter()
        .next() else {
            return Ok(None);
        };

        let target = match meta.target_kind.as_str() {
            "session" => ObservationTarget::Session {
                session_id: meta.target_id,
            },
            _ => ObservationTarget::Run {
                run_id: meta.target_id,
            },
        };
        let description: serde_json::Value =
            serde_json::from_str(&meta.description_json).context(JsonSnafu)?;

        let frame_rows: Vec<FrameRow> = sql_query(
            "SELECT obs_seq, kind, payload
             FROM observation_frames
             WHERE run_id = ?1
             ORDER BY obs_seq ASC",
        )
        .bind::<Text, _>(run_id)
        .load(&mut *conn)?;

        let frames = frame_rows
            .into_iter()
            .map(|row| BinaryObservationFrame {
                kind: if row.kind == "traces" {
                    ObservationFrameKind::Traces
                } else {
                    ObservationFrameKind::Logs
                },
                target: target.clone(),
                run_id: meta.run_id.clone(),
                obs_seq: row.obs_seq.max(0) as u64,
                payload: row.payload,
            })
            .collect();

        Ok(Some(PersistedReplayData {
            target,
            run_id: meta.run_id,
            workflow_id: meta.workflow_id,
            description,
            started_at_ms: meta.started_at_ms,
            finished_at_ms: meta.finished_at_ms,
            exit_code: meta.exit_code,
            signal: meta.signal,
            elapsed_ms: meta.elapsed_ms.max(0) as u64,
            stderr: meta.stderr,
            capture_error: meta.capture_error,
            truncated: meta.truncated != 0,
            last_obs_seq: meta.last_obs_seq.max(0) as u64,
            frames,
        }))
    }

    pub fn query_spans(
        &self,
        run_id: &str,
        flow: Option<&str>,
        name: Option<&str>,
        limit: usize,
    ) -> Result<Option<Vec<SpanRecord>>, ObservationStoreError> {
        let mut conn = self.conn.lock().expect("observation store lock");
        if !run_exists(&mut conn, run_id, flow)? {
            return Ok(None);
        }
        let rows: Vec<SpanRow> = match name {
            Some(name) => sql_query(
                "SELECT run_id, obs_seq, trace_id, span_id, parent_span_id, name, kind,
                        start_time_unix_ns, end_time_unix_ns, duration_ns,
                        status_code, status_message, attributes_json
                 FROM observation_spans
                 WHERE run_id = ?1 AND name = ?2
                 ORDER BY start_time_unix_ns ASC, id ASC
                 LIMIT ?3",
            )
            .bind::<Text, _>(run_id)
            .bind::<Text, _>(name)
            .bind::<BigInt, _>(limit as i64)
            .load(&mut *conn)?,
            None => sql_query(
                "SELECT run_id, obs_seq, trace_id, span_id, parent_span_id, name, kind,
                        start_time_unix_ns, end_time_unix_ns, duration_ns,
                        status_code, status_message, attributes_json
                 FROM observation_spans
                 WHERE run_id = ?1
                 ORDER BY start_time_unix_ns ASC, id ASC
                 LIMIT ?2",
            )
            .bind::<Text, _>(run_id)
            .bind::<BigInt, _>(limit as i64)
            .load(&mut *conn)?,
        };
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let attributes = serde_json::from_str(&row.attributes_json).context(JsonSnafu)?;
            out.push(SpanRecord {
                run_id: row.run_id,
                obs_seq: row.obs_seq.max(0) as u64,
                trace_id: row.trace_id,
                span_id: row.span_id,
                parent_span_id: row.parent_span_id,
                name: row.name,
                kind: row.kind,
                start_time_unix_ns: row.start_time_unix_ns,
                end_time_unix_ns: row.end_time_unix_ns,
                duration_ns: row.duration_ns,
                status_code: row.status_code,
                status_message: row.status_message,
                attributes,
            });
        }
        Ok(Some(out))
    }

    pub fn query_logs(
        &self,
        run_id: &str,
        flow: Option<&str>,
        min_severity: Option<i32>,
        limit: usize,
    ) -> Result<Option<Vec<LogRecord>>, ObservationStoreError> {
        let mut conn = self.conn.lock().expect("observation store lock");
        if !run_exists(&mut conn, run_id, flow)? {
            return Ok(None);
        }
        let rows: Vec<LogRow> = match min_severity {
            Some(min_sev) => sql_query(
                "SELECT run_id, obs_seq, trace_id, span_id, time_unix_ns,
                        severity_number, severity_text, body_json, attributes_json
                 FROM observation_logs
                 WHERE run_id = ?1 AND severity_number >= ?2
                 ORDER BY time_unix_ns ASC, id ASC
                 LIMIT ?3",
            )
            .bind::<Text, _>(run_id)
            .bind::<Integer, _>(min_sev)
            .bind::<BigInt, _>(limit as i64)
            .load(&mut *conn)?,
            None => sql_query(
                "SELECT run_id, obs_seq, trace_id, span_id, time_unix_ns,
                        severity_number, severity_text, body_json, attributes_json
                 FROM observation_logs
                 WHERE run_id = ?1
                 ORDER BY time_unix_ns ASC, id ASC
                 LIMIT ?2",
            )
            .bind::<Text, _>(run_id)
            .bind::<BigInt, _>(limit as i64)
            .load(&mut *conn)?,
        };
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let body = row
                .body_json
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .context(JsonSnafu)?;
            let attributes = serde_json::from_str(&row.attributes_json).context(JsonSnafu)?;
            out.push(LogRecord {
                run_id: row.run_id,
                obs_seq: row.obs_seq.max(0) as u64,
                trace_id: row.trace_id,
                span_id: row.span_id,
                time_unix_ns: row.time_unix_ns,
                severity_number: row.severity_number,
                severity_text: row.severity_text,
                body,
                attributes,
            });
        }
        Ok(Some(out))
    }
}

fn run_exists(
    conn: &mut SqliteConnection,
    run_id: &str,
    flow: Option<&str>,
) -> Result<bool, ObservationStoreError> {
    let rows: Vec<ExistsRow> = match flow {
        Some(flow) => sql_query(
            "SELECT 1 AS found FROM observation_runs WHERE run_id = ?1 AND flow = ?2 LIMIT 1",
        )
        .bind::<Text, _>(run_id)
        .bind::<Text, _>(flow)
        .load(conn)?,
        None => sql_query("SELECT 1 AS found FROM observation_runs WHERE run_id = ?1 LIMIT 1")
            .bind::<Text, _>(run_id)
            .load(conn)?,
    };
    Ok(!rows.is_empty())
}

fn prune_retained_runs(
    conn: &mut SqliteConnection,
    max_retained: usize,
) -> Result<(), ObservationStoreError> {
    sql_query(
        "DELETE FROM observation_runs
         WHERE run_id IN (
             SELECT run_id FROM observation_runs
             WHERE state != 'running'
             ORDER BY started_at_ms DESC, run_id ASC
             LIMIT -1 OFFSET ?1
         )",
    )
    .bind::<BigInt, _>(max_retained as i64)
    .execute(conn)?;
    Ok(())
}

fn target_columns(target: &ObservationTarget) -> (&'static str, &str) {
    match target {
        ObservationTarget::Run { run_id } => ("run", run_id.as_str()),
        ObservationTarget::Session { session_id } => ("session", session_id.as_str()),
    }
}

fn frame_kind_to_str(kind: ObservationFrameKind) -> &'static str {
    match kind {
        ObservationFrameKind::Logs => "logs",
        ObservationFrameKind::Traces => "traces",
    }
}

fn run_state_to_str(state: RunState) -> &'static str {
    match state {
        RunState::Running => "running",
        RunState::Succeeded => "succeeded",
        RunState::Failed => "failed",
        RunState::Cancelled => "cancelled",
    }
}

fn str_to_run_state(raw: &str) -> RunState {
    match raw {
        "running" => RunState::Running,
        "succeeded" => RunState::Succeeded,
        "failed" => RunState::Failed,
        _ => RunState::Cancelled,
    }
}

fn bytes_to_hex(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    Some(out)
}

fn any_value_to_json(value: &AnyValue) -> serde_json::Value {
    match value.value.as_ref() {
        Some(any_value::Value::StringValue(s)) => serde_json::Value::String(s.clone()),
        Some(any_value::Value::BoolValue(b)) => serde_json::Value::Bool(*b),
        Some(any_value::Value::IntValue(i)) => serde_json::Value::from(*i),
        Some(any_value::Value::DoubleValue(d)) => serde_json::Number::from_f64(*d)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Some(any_value::Value::ArrayValue(arr)) => {
            serde_json::Value::Array(arr.values.iter().map(any_value_to_json).collect())
        }
        Some(any_value::Value::KvlistValue(kv)) => kv_list_to_json(&kv.values),
        Some(any_value::Value::BytesValue(bytes)) => {
            serde_json::Value::String(bytes_to_hex(bytes).unwrap_or_default())
        }
        Some(any_value::Value::StringValueStrindex(_)) | None => serde_json::Value::Null,
    }
}

fn kv_list_to_json(attributes: &[KeyValue]) -> serde_json::Value {
    let mut map = serde_json::Map::with_capacity(attributes.len());
    for kv in attributes {
        let val = kv
            .value
            .as_ref()
            .map(any_value_to_json)
            .unwrap_or(serde_json::Value::Null);
        map.insert(kv.key.clone(), val);
    }
    serde_json::Value::Object(map)
}

fn decode_spans(run_id: &str, obs_seq: u64, payload: &[u8]) -> Vec<SpanRecord> {
    let Ok(request) = ExportTraceServiceRequest::decode(payload) else {
        return Vec::new();
    };
    let mut spans = Vec::new();
    for resource_spans in request.resource_spans {
        for scope_spans in resource_spans.scope_spans {
            for span in scope_spans.spans {
                let start = span.start_time_unix_nano as i64;
                let end = span.end_time_unix_nano as i64;
                let (status_code, status_message) = match span.status {
                    Some(status) => (
                        status.code,
                        (!status.message.is_empty()).then_some(status.message),
                    ),
                    None => (0, None),
                };
                spans.push(SpanRecord {
                    run_id: run_id.to_owned(),
                    obs_seq,
                    trace_id: bytes_to_hex(&span.trace_id).unwrap_or_default(),
                    span_id: bytes_to_hex(&span.span_id).unwrap_or_default(),
                    parent_span_id: bytes_to_hex(&span.parent_span_id),
                    name: span.name,
                    kind: span.kind,
                    start_time_unix_ns: start,
                    end_time_unix_ns: end,
                    duration_ns: end.saturating_sub(start),
                    status_code,
                    status_message,
                    attributes: kv_list_to_json(&span.attributes),
                });
            }
        }
    }
    spans
}

fn decode_logs(run_id: &str, obs_seq: u64, payload: &[u8]) -> Vec<LogRecord> {
    let Ok(request) = ExportLogsServiceRequest::decode(payload) else {
        return Vec::new();
    };
    let mut logs = Vec::new();
    for resource_logs in request.resource_logs {
        for scope_logs in resource_logs.scope_logs {
            for record in scope_logs.log_records {
                let time = if record.time_unix_nano != 0 {
                    record.time_unix_nano as i64
                } else {
                    record.observed_time_unix_nano as i64
                };
                logs.push(LogRecord {
                    run_id: run_id.to_owned(),
                    obs_seq,
                    trace_id: bytes_to_hex(&record.trace_id),
                    span_id: bytes_to_hex(&record.span_id),
                    time_unix_ns: time,
                    severity_number: record.severity_number,
                    severity_text: (!record.severity_text.is_empty())
                        .then_some(record.severity_text),
                    body: record.body.as_ref().map(any_value_to_json),
                    attributes: kv_list_to_json(&record.attributes),
                });
            }
        }
    }
    logs
}

#[derive(QueryableByName)]
struct ExistsRow {
    #[diesel(sql_type = Integer)]
    #[allow(dead_code)]
    found: i32,
}

#[derive(QueryableByName)]
struct RunSummaryRow {
    #[diesel(sql_type = Text)]
    run_id: String,
    #[diesel(sql_type = SqlNullable<Text>)]
    flow: Option<String>,
    #[diesel(sql_type = Text)]
    workflow_id: String,
    #[diesel(sql_type = Text)]
    state: String,
    #[diesel(sql_type = BigInt)]
    started_at_ms: i64,
    #[diesel(sql_type = SqlNullable<BigInt>)]
    finished_at_ms: Option<i64>,
    #[diesel(sql_type = BigInt)]
    elapsed_ms: i64,
    #[diesel(sql_type = SqlNullable<Integer>)]
    exit_code: Option<i32>,
    #[diesel(sql_type = SqlNullable<Integer>)]
    signal: Option<i32>,
    #[diesel(sql_type = Text)]
    inputs_json: String,
    #[diesel(sql_type = SqlNullable<Text>)]
    error: Option<String>,
    #[diesel(sql_type = SqlNullable<Text>)]
    capture_error: Option<String>,
}

impl RunSummaryRow {
    fn into_summary(self) -> Result<RunSummary, ObservationStoreError> {
        let inputs: Vec<ConfiguredPort> =
            serde_json::from_str(&self.inputs_json).context(JsonSnafu)?;
        Ok(RunSummary {
            run_id: self.run_id,
            flow: self.flow,
            workflow_id: self.workflow_id,
            state: str_to_run_state(&self.state),
            created_at_ms: self.started_at_ms,
            finished_at_ms: self.finished_at_ms,
            elapsed_ms: self.elapsed_ms.max(0) as u64,
            exit_code: self.exit_code,
            signal: self.signal,
            inputs,
            error: self.error,
            capture_error: self.capture_error,
        })
    }
}

#[derive(QueryableByName)]
struct RunOutputRow {
    #[diesel(sql_type = Text)]
    run_id: String,
    #[diesel(sql_type = Text)]
    stdout: String,
    #[diesel(sql_type = Text)]
    stderr: String,
    #[diesel(sql_type = SqlNullable<Text>)]
    capture_error: Option<String>,
}

#[derive(QueryableByName)]
struct ReplayMetaRow {
    #[diesel(sql_type = Text)]
    run_id: String,
    #[diesel(sql_type = Text)]
    target_kind: String,
    #[diesel(sql_type = Text)]
    target_id: String,
    #[diesel(sql_type = Text)]
    workflow_id: String,
    #[diesel(sql_type = Text)]
    description_json: String,
    #[diesel(sql_type = BigInt)]
    started_at_ms: i64,
    #[diesel(sql_type = SqlNullable<BigInt>)]
    finished_at_ms: Option<i64>,
    #[diesel(sql_type = BigInt)]
    elapsed_ms: i64,
    #[diesel(sql_type = SqlNullable<Integer>)]
    exit_code: Option<i32>,
    #[diesel(sql_type = SqlNullable<Integer>)]
    signal: Option<i32>,
    #[diesel(sql_type = Text)]
    stderr: String,
    #[diesel(sql_type = SqlNullable<Text>)]
    capture_error: Option<String>,
    #[diesel(sql_type = Integer)]
    truncated: i32,
    #[diesel(sql_type = BigInt)]
    last_obs_seq: i64,
}

#[derive(QueryableByName)]
struct FrameRow {
    #[diesel(sql_type = BigInt)]
    obs_seq: i64,
    #[diesel(sql_type = Text)]
    kind: String,
    #[diesel(sql_type = Binary)]
    payload: Vec<u8>,
}

#[derive(QueryableByName)]
struct SpanRow {
    #[diesel(sql_type = Text)]
    run_id: String,
    #[diesel(sql_type = BigInt)]
    obs_seq: i64,
    #[diesel(sql_type = Text)]
    trace_id: String,
    #[diesel(sql_type = Text)]
    span_id: String,
    #[diesel(sql_type = SqlNullable<Text>)]
    parent_span_id: Option<String>,
    #[diesel(sql_type = Text)]
    name: String,
    #[diesel(sql_type = Integer)]
    kind: i32,
    #[diesel(sql_type = BigInt)]
    start_time_unix_ns: i64,
    #[diesel(sql_type = BigInt)]
    end_time_unix_ns: i64,
    #[diesel(sql_type = BigInt)]
    duration_ns: i64,
    #[diesel(sql_type = Integer)]
    status_code: i32,
    #[diesel(sql_type = SqlNullable<Text>)]
    status_message: Option<String>,
    #[diesel(sql_type = Text)]
    attributes_json: String,
}

#[derive(QueryableByName)]
struct LogRow {
    #[diesel(sql_type = Text)]
    run_id: String,
    #[diesel(sql_type = BigInt)]
    obs_seq: i64,
    #[diesel(sql_type = SqlNullable<Text>)]
    trace_id: Option<String>,
    #[diesel(sql_type = SqlNullable<Text>)]
    span_id: Option<String>,
    #[diesel(sql_type = BigInt)]
    time_unix_ns: i64,
    #[diesel(sql_type = Integer)]
    severity_number: i32,
    #[diesel(sql_type = SqlNullable<Text>)]
    severity_text: Option<String>,
    #[diesel(sql_type = SqlNullable<Text>)]
    body_json: Option<String>,
    #[diesel(sql_type = Text)]
    attributes_json: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry_proto::tonic::{
        common::v1::{ArrayValue, KeyValueList},
        logs::v1::{LogRecord as ProtoLogRecord, ResourceLogs, ScopeLogs},
        trace::v1::{ResourceSpans, ScopeSpans, Span, Status},
    };
    use serde_json::json;

    fn kv(key: &str, value: Option<any_value::Value>) -> KeyValue {
        KeyValue {
            key: key.into(),
            value: Some(AnyValue { value }),
            ..Default::default()
        }
    }

    fn sample_trace_payload() -> Vec<u8> {
        let req = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![
                        Span {
                            trace_id: vec![0xaa; 16],
                            span_id: vec![0xbb; 8],
                            parent_span_id: vec![],
                            name: "workflow.run".into(),
                            kind: 1,
                            start_time_unix_nano: 1_000,
                            end_time_unix_nano: 5_000,
                            attributes: vec![
                                kv("str", Some(any_value::Value::StringValue("hello".into()))),
                                kv("flag", Some(any_value::Value::BoolValue(true))),
                                kv("num", Some(any_value::Value::IntValue(42))),
                                kv("dbl", Some(any_value::Value::DoubleValue(1.5))),
                                kv(
                                    "arr",
                                    Some(any_value::Value::ArrayValue(ArrayValue {
                                        values: vec![AnyValue {
                                            value: Some(any_value::Value::IntValue(7)),
                                        }],
                                    })),
                                ),
                                kv(
                                    "kv",
                                    Some(any_value::Value::KvlistValue(KeyValueList {
                                        values: vec![kv(
                                            "inner",
                                            Some(any_value::Value::BytesValue(vec![0x0f, 0xa0])),
                                        )],
                                    })),
                                ),
                                kv("empty", None),
                            ],
                            status: Some(Status {
                                message: "ok-msg".into(),
                                code: 1,
                            }),
                            ..Default::default()
                        },
                        Span {
                            trace_id: vec![0xaa; 16],
                            span_id: vec![0xcc; 8],
                            parent_span_id: vec![0xbb; 8],
                            name: "node.exec".into(),
                            kind: 2,
                            start_time_unix_nano: 2_000,
                            end_time_unix_nano: 3_500,
                            status: None,
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        req.encode_to_vec()
    }

    fn sample_logs_payload() -> Vec<u8> {
        let req = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![
                        ProtoLogRecord {
                            time_unix_nano: 2_500,
                            severity_number: 9,
                            severity_text: "INFO".into(),
                            body: Some(AnyValue {
                                value: Some(any_value::Value::StringValue("started".into())),
                            }),
                            trace_id: vec![0xaa; 16],
                            span_id: vec![0xbb; 8],
                            attributes: vec![kv(
                                "node",
                                Some(any_value::Value::StringValue("params".into())),
                            )],
                            ..Default::default()
                        },
                        ProtoLogRecord {
                            time_unix_nano: 0,
                            observed_time_unix_nano: 3_000,
                            severity_number: 17,
                            severity_text: "ERROR".into(),
                            body: Some(AnyValue {
                                value: Some(any_value::Value::StringValue("failed".into())),
                            }),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        req.encode_to_vec()
    }

    #[test]
    fn persists_runs_frames_indexed_spans_logs_reconciles_and_prunes() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("nested/observations.sqlite");
        let store = ObservationStore::open(&db, 2).unwrap();
        let mode = fs::metadata(&db).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Start a workflow run, write trace + log + invalid-protobuf frames, then finish.
        store
            .record_run_started(&StartedObservationRun {
                run_id: "r1".into(),
                target: ObservationTarget::Run {
                    run_id: "r1".into(),
                },
                flow: Some("alpha".into()),
                workflow_id: "wf-1".into(),
                description: json!({"workflow_id": "wf-1"}),
                started_at_ms: 100,
                inputs: vec![ConfiguredPort {
                    name: "params.msg".into(),
                    secret: false,
                    value: Some(json!("hi")),
                }],
            })
            .unwrap();

        let trace_bytes = sample_trace_payload();
        let log_bytes = sample_logs_payload();
        store
            .record_frame(
                &BinaryObservationFrame {
                    kind: ObservationFrameKind::Traces,
                    target: ObservationTarget::Run {
                        run_id: "r1".into(),
                    },
                    run_id: "r1".into(),
                    obs_seq: 1,
                    payload: trace_bytes.clone(),
                },
                false,
            )
            .unwrap();
        store
            .record_frame(
                &BinaryObservationFrame {
                    kind: ObservationFrameKind::Logs,
                    target: ObservationTarget::Run {
                        run_id: "r1".into(),
                    },
                    run_id: "r1".into(),
                    obs_seq: 2,
                    payload: log_bytes.clone(),
                },
                false,
            )
            .unwrap();
        // Corrupt protobuf bytes are still stored as a raw frame without failing indexing.
        store
            .record_frame(
                &BinaryObservationFrame {
                    kind: ObservationFrameKind::Traces,
                    target: ObservationTarget::Run {
                        run_id: "r1".into(),
                    },
                    run_id: "r1".into(),
                    obs_seq: 3,
                    payload: vec![0xff, 0xff, 0xff],
                },
                true,
            )
            .unwrap();
        store
            .record_frame(
                &BinaryObservationFrame {
                    kind: ObservationFrameKind::Logs,
                    target: ObservationTarget::Run {
                        run_id: "r1".into(),
                    },
                    run_id: "r1".into(),
                    obs_seq: 4,
                    payload: vec![0xff, 0xff, 0xff],
                },
                true,
            )
            .unwrap();

        store
            .record_run_finished(&FinishedObservationRun {
                run_id: "r1".into(),
                state: RunState::Succeeded,
                finished_at_ms: 150,
                elapsed_ms: 50,
                exit_code: Some(0),
                signal: None,
                stdout: "{\"ok\":true}\n".into(),
                stderr: "stderr-line\n".into(),
                error: None,
                capture_error: None,
                truncated: false,
                last_obs_seq: 4,
            })
            .unwrap();

        // Verify workflow run summary, output, and replay.
        let summary = store
            .get_workflow_run("r1", Some("alpha"))
            .unwrap()
            .unwrap();
        assert_eq!(summary.state, RunState::Succeeded);
        assert_eq!(summary.exit_code, Some(0));
        assert!(
            store
                .get_workflow_run("r1", Some("other"))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store.list_workflow_runs(Some("alpha"), 10).unwrap().len(),
            1
        );
        assert_eq!(store.list_workflow_runs(None, 10).unwrap().len(), 1);

        let output = store
            .get_workflow_run_output("r1", Some("alpha"))
            .unwrap()
            .unwrap();
        assert_eq!(output.stdout, "{\"ok\":true}\n");
        assert_eq!(output.stderr, "stderr-line\n");
        assert!(store.get_workflow_run_output("r1", None).unwrap().is_some());

        let replay = store.load_replay_data("r1").unwrap().unwrap();
        assert!(replay.truncated);
        assert_eq!(replay.last_obs_seq, 4);
        assert_eq!(replay.frames.len(), 4);
        assert_eq!(replay.frames[0].payload, trace_bytes);
        assert_eq!(replay.frames[1].payload, log_bytes);
        assert!(store.load_replay_data("missing").unwrap().is_none());
        assert!(format!("{store:?}").contains("ObservationStore"));
        assert_eq!(store.max_retained_runs(), 2);

        // Verify Layer 2 span & log queries (unfiltered, filtered, and missing run/wrong flow).
        let spans = store.query_spans("r1", None, None, 10).unwrap().unwrap();
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].name, "workflow.run");
        assert_eq!(spans[0].duration_ns, 4_000);
        assert_eq!(spans[0].status_message.as_deref(), Some("ok-msg"));
        assert_eq!(spans[0].attributes["kv"]["inner"], json!("0fa0"));
        assert_eq!(spans[1].parent_span_id, Some("bb".repeat(8)));

        let filtered_spans = store
            .query_spans("r1", Some("alpha"), Some("node.exec"), 10)
            .unwrap()
            .unwrap();
        assert_eq!(filtered_spans.len(), 1);
        assert!(
            store
                .query_spans("r1", Some("other"), None, 10)
                .unwrap()
                .is_none()
        );

        let all_logs = store.query_logs("r1", None, None, 10).unwrap().unwrap();
        assert_eq!(all_logs.len(), 2);
        assert_eq!(all_logs[0].severity_text.as_deref(), Some("INFO"));
        assert_eq!(all_logs[1].time_unix_ns, 3_000);
        let err_logs = store
            .query_logs("r1", Some("alpha"), Some(17), 10)
            .unwrap()
            .unwrap();
        assert_eq!(err_logs.len(), 1);
        assert_eq!(err_logs[0].body, Some(json!("failed")));
        assert!(
            store
                .query_logs("missing", None, None, 10)
                .unwrap()
                .is_none()
        );

        // Record a session run (left running) and two more finished runs to exercise
        // startup reconciliation and max_retained_runs=2 pruning (cascading frames/spans/logs).
        for (id, started, state) in [
            ("r2", 200, RunState::Failed),
            ("r3", 300, RunState::Cancelled),
        ] {
            store
                .record_run_started(&StartedObservationRun {
                    run_id: id.into(),
                    target: ObservationTarget::Run { run_id: id.into() },
                    flow: Some("alpha".into()),
                    workflow_id: "wf-1".into(),
                    description: json!({}),
                    started_at_ms: started,
                    inputs: vec![],
                })
                .unwrap();
            store
                .record_run_finished(&FinishedObservationRun {
                    run_id: id.into(),
                    state,
                    finished_at_ms: started + 10,
                    elapsed_ms: 10,
                    exit_code: Some(1),
                    signal: None,
                    stdout: String::new(),
                    stderr: String::new(),
                    error: Some("err".into()),
                    capture_error: None,
                    truncated: false,
                    last_obs_seq: 0,
                })
                .unwrap();
        }
        // r1 was pruned because max_retained_runs == 2 (r3 and r2 remain).
        assert!(store.get_workflow_run("r1", None).unwrap().is_none());
        assert!(store.get_workflow_run("r2", None).unwrap().is_some());
        assert!(store.get_workflow_run("r3", None).unwrap().is_some());

        // Active session run left open across reopen is reconciled to Cancelled.
        store
            .record_run_started(&StartedObservationRun {
                run_id: "s-run-1".into(),
                target: ObservationTarget::Session {
                    session_id: "sess-1".into(),
                },
                flow: Some("chat".into()),
                workflow_id: "wf-chat".into(),
                description: json!({}),
                started_at_ms: 400,
                inputs: vec![],
            })
            .unwrap();
        drop(store);

        let reopened = ObservationStore::open(&db, 2).unwrap();
        let reconciled = reopened.load_replay_data("s-run-1").unwrap().unwrap();
        assert_eq!(
            reconciled.target,
            ObservationTarget::Session {
                session_id: "sess-1".into()
            }
        );
        assert!(reconciled.finished_at_ms.is_some());

        // Exercise RunState::Running string roundtrip too.
        assert_eq!(
            str_to_run_state(run_state_to_str(RunState::Running)),
            RunState::Running
        );
    }
}
