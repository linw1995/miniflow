//! SQLite WAL persistence for workflow run history, raw OTLP frames, and indexed spans/logs.

use crate::server::{
    observation::unix_ms,
    observation_schema::{
        observation_frames, observation_logs, observation_runs, observation_spans,
    },
};
use diesel::{
    Connection, ExpressionMethods, Insertable, OptionalExtension, QueryDsl, Queryable, RunQueryDsl,
    Selectable, SelectableHelper, SqliteConnection, connection::SimpleConnection, sqlite::Sqlite,
};
use diesel_migrations::{EmbeddedMigrations, MigrationHarness, embed_migrations};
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
    error::Error,
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// Default maximum number of completed runs retained in `observations.sqlite`.
pub const DEFAULT_MAX_RETAINED_STORE_RUNS: usize = 500;

pub const MIGRATIONS: EmbeddedMigrations = embed_migrations!("migrations");
const CONNECTION_PRAGMAS: &str = "PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;";

#[derive(Debug, Snafu)]
pub enum ObservationStoreError {
    #[snafu(display("could not prepare observation database {path:?}: {source}"))]
    Io { path: PathBuf, source: io::Error },
    #[snafu(display("could not open observation database {path:?}: {source}"))]
    Connect {
        path: PathBuf,
        source: diesel::ConnectionError,
    },
    #[snafu(display("could not migrate observation database: {source}"))]
    Migration {
        source: Box<dyn Error + Send + Sync>,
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
        let mut conn = connect(path)?;
        if path.exists() {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).context(IoSnafu {
                path: path.to_path_buf(),
            })?;
        }
        conn.run_pending_migrations(MIGRATIONS)
            .context(MigrationSnafu)?;

        // Reconcile any runs left active by a previous unclean shutdown.
        let now = unix_ms();
        diesel::update(observation_runs::table.filter(observation_runs::state.eq("running")))
            .set((
                observation_runs::state.eq("cancelled"),
                observation_runs::finished_at_ms.eq(Some(now)),
                observation_runs::error.eq(Some("server restarted while run was active")),
            ))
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
        let row = NewObservationRun {
            run_id: &run.run_id,
            target_kind,
            target_id,
            flow: run.flow.as_deref(),
            workflow_id: &run.workflow_id,
            description_json: &description_json,
            state: "running",
            started_at_ms: run.started_at_ms,
            inputs_json: &inputs_json,
        };
        let mut conn = self.conn.lock().expect("observation store lock");
        diesel::replace_into(observation_runs::table)
            .values(&row)
            .execute(&mut *conn)?;
        Ok(())
    }

    pub fn record_run_finished(
        &self,
        finished: &FinishedObservationRun,
    ) -> Result<(), ObservationStoreError> {
        let mut conn = self.conn.lock().expect("observation store lock");
        conn.transaction::<(), ObservationStoreError, _>(|conn| {
            let (prev_truncated, prev_seq) = observation_runs::table
                .find(&finished.run_id)
                .select((observation_runs::truncated, observation_runs::last_obs_seq))
                .first::<(bool, i64)>(conn)
                .optional()?
                .unwrap_or((false, 0));
            let truncated = prev_truncated || finished.truncated;
            let last_obs_seq = prev_seq.max(finished.last_obs_seq as i64);

            diesel::update(observation_runs::table.find(&finished.run_id))
                .set((
                    observation_runs::state.eq(run_state_to_str(finished.state)),
                    observation_runs::finished_at_ms.eq(Some(finished.finished_at_ms)),
                    observation_runs::elapsed_ms.eq(finished.elapsed_ms as i64),
                    observation_runs::exit_code.eq(finished.exit_code),
                    observation_runs::signal.eq(finished.signal),
                    observation_runs::stdout.eq(&finished.stdout),
                    observation_runs::stderr.eq(&finished.stderr),
                    observation_runs::error.eq(finished.error.as_deref()),
                    observation_runs::capture_error.eq(finished.capture_error.as_deref()),
                    observation_runs::truncated.eq(truncated),
                    observation_runs::last_obs_seq.eq(last_obs_seq),
                ))
                .execute(conn)?;

            prune_retained_runs(conn, self.max_retained_runs)?;
            Ok(())
        })
    }

    /// Persist a raw OTLP frame (Layer 1) and index its decoded spans or logs (Layer 2).
    pub fn record_frame(
        &self,
        frame: &BinaryObservationFrame,
        frame_truncated: bool,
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
            let frame_row = NewObservationFrame {
                run_id: &frame.run_id,
                obs_seq: frame.obs_seq as i64,
                kind: kind_str,
                payload: frame.payload.as_slice(),
                recorded_at_ms: now,
            };
            diesel::replace_into(observation_frames::table)
                .values(&frame_row)
                .execute(conn)?;

            let (prev_truncated, prev_seq) = observation_runs::table
                .find(&frame.run_id)
                .select((observation_runs::truncated, observation_runs::last_obs_seq))
                .first::<(bool, i64)>(conn)
                .optional()?
                .unwrap_or((false, 0));
            diesel::update(observation_runs::table.find(&frame.run_id))
                .set((
                    observation_runs::truncated.eq(prev_truncated || frame_truncated),
                    observation_runs::last_obs_seq.eq(prev_seq.max(frame.obs_seq as i64)),
                ))
                .execute(conn)?;

            for span in &spans {
                let attrs = serde_json::to_string(&span.attributes).context(JsonSnafu)?;
                let span_row = NewObservationSpan {
                    run_id: &span.run_id,
                    obs_seq: span.obs_seq as i64,
                    trace_id: &span.trace_id,
                    span_id: &span.span_id,
                    parent_span_id: span.parent_span_id.as_deref(),
                    name: &span.name,
                    kind: span.kind,
                    start_time_unix_ns: span.start_time_unix_ns,
                    end_time_unix_ns: span.end_time_unix_ns,
                    duration_ns: span.duration_ns,
                    status_code: span.status_code,
                    status_message: span.status_message.as_deref(),
                    attributes_json: &attrs,
                };
                diesel::insert_into(observation_spans::table)
                    .values(&span_row)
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
                let log_row = NewObservationLog {
                    run_id: &log.run_id,
                    obs_seq: log.obs_seq as i64,
                    trace_id: log.trace_id.as_deref(),
                    span_id: log.span_id.as_deref(),
                    time_unix_ns: log.time_unix_ns,
                    severity_number: log.severity_number,
                    severity_text: log.severity_text.as_deref(),
                    body_json: body_json.as_deref(),
                    attributes_json: &attrs,
                };
                diesel::insert_into(observation_logs::table)
                    .values(&log_row)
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
        let mut query = observation_runs::table
            .select(RunSummaryRow::as_select())
            .filter(observation_runs::target_kind.eq("run"))
            .into_boxed::<Sqlite>();
        if let Some(flow) = flow {
            query = query.filter(observation_runs::flow.eq(flow));
        }
        let rows: Vec<RunSummaryRow> = query
            .order((
                observation_runs::started_at_ms.desc(),
                observation_runs::run_id.asc(),
            ))
            .limit(limit as i64)
            .load(&mut *conn)?;
        rows.into_iter().map(RunSummaryRow::into_summary).collect()
    }

    pub fn get_workflow_run(
        &self,
        run_id: &str,
        flow: Option<&str>,
    ) -> Result<Option<RunSummary>, ObservationStoreError> {
        let mut conn = self.conn.lock().expect("observation store lock");
        let mut query = observation_runs::table
            .select(RunSummaryRow::as_select())
            .filter(observation_runs::target_kind.eq("run"))
            .filter(observation_runs::run_id.eq(run_id))
            .into_boxed::<Sqlite>();
        if let Some(flow) = flow {
            query = query.filter(observation_runs::flow.eq(flow));
        }
        let row: Option<RunSummaryRow> = query.first(&mut *conn).optional()?;
        row.map(RunSummaryRow::into_summary).transpose()
    }

    pub fn get_workflow_run_output(
        &self,
        run_id: &str,
        flow: Option<&str>,
    ) -> Result<Option<RunOutputReply>, ObservationStoreError> {
        let mut conn = self.conn.lock().expect("observation store lock");
        let mut query = observation_runs::table
            .select(RunOutputRow::as_select())
            .filter(observation_runs::target_kind.eq("run"))
            .filter(observation_runs::run_id.eq(run_id))
            .into_boxed::<Sqlite>();
        if let Some(flow) = flow {
            query = query.filter(observation_runs::flow.eq(flow));
        }
        let row: Option<RunOutputRow> = query.first(&mut *conn).optional()?;
        Ok(row.map(|row| RunOutputReply {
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
        let Some(meta) = observation_runs::table
            .find(run_id)
            .select(ReplayMetaRow::as_select())
            .first::<ReplayMetaRow>(&mut *conn)
            .optional()?
        else {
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

        let frame_rows: Vec<FrameRow> = observation_frames::table
            .filter(observation_frames::run_id.eq(run_id))
            .order(observation_frames::obs_seq.asc())
            .select(FrameRow::as_select())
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
            truncated: meta.truncated,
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
        let mut query = observation_spans::table
            .select(SpanRow::as_select())
            .filter(observation_spans::run_id.eq(run_id))
            .into_boxed::<Sqlite>();
        if let Some(name) = name {
            query = query.filter(observation_spans::name.eq(name));
        }
        let rows: Vec<SpanRow> = query
            .order((
                observation_spans::start_time_unix_ns.asc(),
                observation_spans::id.asc(),
            ))
            .limit(limit as i64)
            .load(&mut *conn)?;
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
        let mut query = observation_logs::table
            .select(LogRow::as_select())
            .filter(observation_logs::run_id.eq(run_id))
            .into_boxed::<Sqlite>();
        if let Some(min_sev) = min_severity {
            query = query.filter(observation_logs::severity_number.ge(min_sev));
        }
        let rows: Vec<LogRow> = query
            .order((
                observation_logs::time_unix_ns.asc(),
                observation_logs::id.asc(),
            ))
            .limit(limit as i64)
            .load(&mut *conn)?;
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

fn connect(path: &Path) -> Result<SqliteConnection, ObservationStoreError> {
    let location = path.to_string_lossy();
    let mut conn = SqliteConnection::establish(&location).context(ConnectSnafu {
        path: path.to_path_buf(),
    })?;
    conn.batch_execute(CONNECTION_PRAGMAS)?;
    Ok(conn)
}

fn run_exists(
    conn: &mut SqliteConnection,
    run_id: &str,
    flow: Option<&str>,
) -> Result<bool, ObservationStoreError> {
    let mut query = observation_runs::table
        .select(observation_runs::run_id)
        .filter(observation_runs::run_id.eq(run_id))
        .into_boxed::<Sqlite>();
    if let Some(flow) = flow {
        query = query.filter(observation_runs::flow.eq(flow));
    }
    let found: Option<String> = query.first(conn).optional()?;
    Ok(found.is_some())
}

fn prune_retained_runs(
    conn: &mut SqliteConnection,
    max_retained: usize,
) -> Result<(), ObservationStoreError> {
    let stale_ids: Vec<String> = observation_runs::table
        .filter(observation_runs::state.ne("running"))
        .order((
            observation_runs::started_at_ms.desc(),
            observation_runs::run_id.asc(),
        ))
        .limit(i64::MAX)
        .offset(max_retained as i64)
        .select(observation_runs::run_id)
        .load(conn)?;
    if !stale_ids.is_empty() {
        diesel::delete(observation_runs::table.filter(observation_runs::run_id.eq_any(stale_ids)))
            .execute(conn)?;
    }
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

#[derive(Insertable)]
#[diesel(table_name = observation_runs)]
struct NewObservationRun<'a> {
    run_id: &'a str,
    target_kind: &'a str,
    target_id: &'a str,
    flow: Option<&'a str>,
    workflow_id: &'a str,
    description_json: &'a str,
    state: &'a str,
    started_at_ms: i64,
    inputs_json: &'a str,
}

#[derive(Insertable)]
#[diesel(table_name = observation_frames)]
struct NewObservationFrame<'a> {
    run_id: &'a str,
    obs_seq: i64,
    kind: &'a str,
    payload: &'a [u8],
    recorded_at_ms: i64,
}

#[derive(Insertable)]
#[diesel(table_name = observation_spans)]
struct NewObservationSpan<'a> {
    run_id: &'a str,
    obs_seq: i64,
    trace_id: &'a str,
    span_id: &'a str,
    parent_span_id: Option<&'a str>,
    name: &'a str,
    kind: i32,
    start_time_unix_ns: i64,
    end_time_unix_ns: i64,
    duration_ns: i64,
    status_code: i32,
    status_message: Option<&'a str>,
    attributes_json: &'a str,
}

#[derive(Insertable)]
#[diesel(table_name = observation_logs)]
struct NewObservationLog<'a> {
    run_id: &'a str,
    obs_seq: i64,
    trace_id: Option<&'a str>,
    span_id: Option<&'a str>,
    time_unix_ns: i64,
    severity_number: i32,
    severity_text: Option<&'a str>,
    body_json: Option<&'a str>,
    attributes_json: &'a str,
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = observation_runs)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct RunSummaryRow {
    run_id: String,
    flow: Option<String>,
    workflow_id: String,
    state: String,
    started_at_ms: i64,
    finished_at_ms: Option<i64>,
    elapsed_ms: i64,
    exit_code: Option<i32>,
    signal: Option<i32>,
    inputs_json: String,
    error: Option<String>,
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

#[derive(Queryable, Selectable)]
#[diesel(table_name = observation_runs)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct RunOutputRow {
    run_id: String,
    stdout: String,
    stderr: String,
    capture_error: Option<String>,
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = observation_runs)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct ReplayMetaRow {
    run_id: String,
    target_kind: String,
    target_id: String,
    workflow_id: String,
    description_json: String,
    started_at_ms: i64,
    finished_at_ms: Option<i64>,
    elapsed_ms: i64,
    exit_code: Option<i32>,
    signal: Option<i32>,
    stderr: String,
    capture_error: Option<String>,
    truncated: bool,
    last_obs_seq: i64,
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = observation_frames)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct FrameRow {
    obs_seq: i64,
    kind: String,
    payload: Vec<u8>,
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = observation_spans)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct SpanRow {
    run_id: String,
    obs_seq: i64,
    trace_id: String,
    span_id: String,
    parent_span_id: Option<String>,
    name: String,
    kind: i32,
    start_time_unix_ns: i64,
    end_time_unix_ns: i64,
    duration_ns: i64,
    status_code: i32,
    status_message: Option<String>,
    attributes_json: String,
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = observation_logs)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct LogRow {
    run_id: String,
    obs_seq: i64,
    trace_id: Option<String>,
    span_id: Option<String>,
    time_unix_ns: i64,
    severity_number: i32,
    severity_text: Option<String>,
    body_json: Option<String>,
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
    fn migrations_round_trip_down_and_up() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("observations.sqlite");
        let _store = ObservationStore::open(&db, 10).unwrap();
        let mut conn = connect(&db).unwrap();
        conn.revert_all_migrations(MIGRATIONS).unwrap();
        conn.run_pending_migrations(MIGRATIONS).unwrap();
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

        // Record two more finished runs to exercise max_retained_runs=2 pruning (cascading rows).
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
