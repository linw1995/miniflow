//! Bounded loopback OTLP/HTTP reception for one local workflow session.

use crate::logs::{LogSnapshot, LogStore};
use crate::snapshots::{HistorySnapshot, SnapshotCapture, SpanData};
use crate::state::{
    Admission, IterationEvent, IterationRecord, SessionState, StateError, StateSnapshot,
};
use crate::traces::{TraceSnapshot, TraceSpan, TraceStore};
use http_body_util::{BodyExt, Full};
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
    http::{Method, header},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use mf_telemetry::{
    INSTRUMENTATION_SCOPE,
    description::WorkflowDescription,
    identity::{RunId, WorkflowId},
    observation::LocalRecord,
    wire::{TraceContext, WireRecord},
};
use opentelemetry_proto::tonic::{
    collector::{logs::v1::ExportLogsServiceRequest, trace::v1::ExportTraceServiceRequest},
    common::v1::{AnyValue, KeyValue, any_value},
    logs::v1::LogRecord,
};
use prost::Message;
use serde_json::{Map, Value};
use snafu::{ResultExt, Snafu, ensure};
use std::{
    convert::Infallible,
    io,
    net::TcpListener,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};
use tokio::sync::{Semaphore, oneshot};

pub const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_RECORDS_PER_REQUEST: usize = 1024;
pub const MAX_ACTIVE_CONNECTIONS: usize = 16;
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
pub const CONNECTION_LIFETIME: Duration = Duration::from_secs(5);
const MAX_VALUE_DEPTH: usize = 8;
const MAX_COLLECTION_ITEMS: usize = 1024;

/// Raw OTLP protobuf request category captured by a receiver tap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtlpFrameKind {
    Logs,
    Traces,
}

/// Non-blocking callback invoked with each validated raw OTLP protobuf payload.
pub type OtlpTap = Arc<dyn Fn(OtlpFrameKind, &[u8]) + Send + Sync>;

#[derive(Debug, Snafu)]
pub enum ReceiverError {
    #[snafu(display("could not bind loopback OTLP receiver: {source}"))]
    Bind { source: io::Error },
    #[snafu(display("could not initialize OTLP receiver runtime: {source}"))]
    Runtime { source: io::Error },
    #[snafu(display("could not initialize workflow state: {source}"))]
    State { source: StateError },
    #[snafu(display("could not ingest OTLP payload: {message}"))]
    Ingest { message: String },
}

#[derive(Debug, Snafu)]
enum IngestError {
    #[snafu(transparent)]
    Protobuf { source: prost::DecodeError },
    #[snafu(transparent)]
    Contract { source: mf_telemetry::ContractError },
    #[snafu(transparent)]
    State { source: StateError },
    #[snafu(transparent)]
    Snapshot {
        source: Arc<crate::snapshots::CaptureError>,
    },
    #[snafu(transparent)]
    Json { source: serde_json::Error },
    #[snafu(transparent)]
    CallEvent { source: mf_chat::CallEventError },
    #[snafu(display("{message}"))]
    Invalid { message: String },
}

struct Context {
    state: Arc<Mutex<SessionState>>,
    snapshots: Mutex<SnapshotCapture>,
    traces: Mutex<TraceStore>,
    logs: Mutex<LogStore>,
    calls: Mutex<mf_chat::CallEventCollector>,
    parent_events: Option<mf_telemetry::events::EventCollector>,
    subagents: Option<Arc<mf_chat::SubAgentObserver>>,
    tools: mf_chat::ToolExecutionMetrics,
    workflow_id: WorkflowId,
    run: RunId,
    run_id: String,
    tap: Option<OtlpTap>,
}

pub struct LoopbackReceiver {
    endpoint: String,
    context: Arc<Context>,
    stop: Option<oneshot::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

/// Build the shared session context without a listener or serving thread.
fn session_context(
    description: WorkflowDescription,
    run_id: RunId,
    tap: Option<OtlpTap>,
) -> Result<Arc<Context>, ReceiverError> {
    let workflow_id = description.workflow_id.clone();
    let state = SessionState::new(description, run_id).context(StateSnafu)?;
    Ok(Arc::new(Context {
        state: Arc::new(Mutex::new(state)),
        snapshots: Mutex::new(SnapshotCapture::default()),
        traces: Mutex::new(TraceStore::default()),
        logs: Mutex::new(LogStore::default()),
        calls: Mutex::new(mf_chat::CallEventCollector::default()),
        parent_events: mf_telemetry::events::EventCollector::current(),
        subagents: mf_chat::SubAgentObserver::current(),
        tools: mf_chat::ToolExecutionMetrics::default(),
        workflow_id,
        run: run_id,
        run_id: run_id.to_string(),
        tap,
    }))
}

impl LoopbackReceiver {
    pub fn bind(description: WorkflowDescription, run_id: RunId) -> Result<Self, ReceiverError> {
        Self::bind_with_tap(description, run_id, None)
    }

    pub fn bind_with_tap(
        description: WorkflowDescription,
        run_id: RunId,
        tap: Option<OtlpTap>,
    ) -> Result<Self, ReceiverError> {
        let context = session_context(description, run_id, tap)?;
        let listener = TcpListener::bind("127.0.0.1:0").context(BindSnafu)?;
        let endpoint = format!("http://{}", listener.local_addr().context(BindSnafu)?);
        listener.set_nonblocking(true).context(BindSnafu)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .context(RuntimeSnafu)?;
        let listener = {
            let _entered = runtime.enter();
            tokio::net::TcpListener::from_std(listener).context(RuntimeSnafu)?
        };
        let (stop, stopped) = oneshot::channel();
        let shared = Arc::clone(&context);
        let worker = thread::spawn(move || runtime.block_on(serve(listener, shared, stopped)));
        Ok(Self {
            endpoint,
            context,
            stop: Some(stop),
            worker: Some(worker),
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn reader(&self) -> ObservationReader {
        ObservationReader {
            context: Arc::clone(&self.context),
        }
    }
    pub fn snapshot(&self) -> StateSnapshot {
        self.reader().snapshot()
    }
    pub fn snapshot_shared(&self) -> Arc<StateSnapshot> {
        self.reader().snapshot_shared()
    }
    pub fn trace_snapshot(&self) -> Arc<TraceSnapshot> {
        self.reader().trace_snapshot()
    }
    pub fn log_snapshot(&self) -> Arc<LogSnapshot> {
        self.reader().log_snapshot()
    }
    pub fn data_snapshot(&self) -> Arc<HistorySnapshot> {
        self.reader().data_snapshot()
    }
    pub fn span_data(&self, trace_id: &[u8], span_id: &[u8]) -> SpanData {
        self.reader().span_data(trace_id, span_id)
    }
    pub fn history_snapshot(&self, selected: Option<usize>, rows: usize) -> HistorySnapshot {
        self.reader().history_snapshot(selected, rows)
    }
    pub fn history_len(&self) -> usize {
        self.reader().history_len()
    }

    pub fn finish(&mut self) -> StateSnapshot {
        self.finish_with_interruption(false)
    }

    pub fn finish_with_interruption(&mut self, interrupted: bool) -> StateSnapshot {
        self.stop();
        self.context.tools.close(interrupted);
        self.context
            .snapshots
            .lock()
            .expect("snapshot capture was not poisoned")
            .finish();
        let mut state = self
            .context
            .state
            .lock()
            .expect("receiver state was not poisoned");
        state.close();
        state.snapshot()
    }

    fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for LoopbackReceiver {
    fn drop(&mut self) {
        if self.worker.is_some() {
            self.finish();
        }
    }
}

#[derive(Clone)]
pub struct ObservationReader {
    context: Arc<Context>,
}

impl ObservationReader {
    /// Build a reader for a session that never receives workflow records.
    ///
    /// Graph previews inspect a compiled workflow without launching it, so the
    /// session state stays at its initial, empty snapshot.
    pub fn detached(
        description: WorkflowDescription,
        run_id: RunId,
    ) -> Result<Self, ReceiverError> {
        Ok(Self {
            context: session_context(description, run_id, None)?,
        })
    }

    /// Ingest a raw OTLP `/v1/logs` protobuf payload into this reader's local state.
    pub fn ingest_logs_protobuf(&self, bytes: &[u8]) -> Result<(), ReceiverError> {
        receive_logs(bytes, &self.context).map_err(|error| {
            IngestSnafu {
                message: error.to_string(),
            }
            .build()
        })
    }

    /// Ingest a raw OTLP `/v1/traces` protobuf payload into this reader's local state.
    pub fn ingest_traces_protobuf(&self, bytes: &[u8]) -> Result<(), ReceiverError> {
        receive_traces(bytes, &self.context).map_err(|error| {
            IngestSnafu {
                message: error.to_string(),
            }
            .build()
        })
    }

    /// Mark a remotely observed run as finished and close open tool/snapshot/state tracking.
    pub fn finish_with_interruption(&self, interrupted: bool) {
        self.context.tools.close(interrupted);
        self.context
            .snapshots
            .lock()
            .expect("snapshot capture was not poisoned")
            .finish();
        self.context
            .state
            .lock()
            .expect("receiver state was not poisoned")
            .close();
    }

    pub fn run_id(&self) -> RunId {
        self.context.run
    }

    pub fn snapshot(&self) -> StateSnapshot {
        self.context
            .state
            .lock()
            .expect("receiver state was not poisoned")
            .snapshot()
    }

    pub fn snapshot_shared(&self) -> Arc<StateSnapshot> {
        self.context
            .state
            .lock()
            .expect("receiver state was not poisoned")
            .snapshot_shared()
    }

    pub fn trace_snapshot(&self) -> Arc<TraceSnapshot> {
        self.context
            .traces
            .lock()
            .expect("trace store was not poisoned")
            .snapshot()
    }

    pub fn log_snapshot(&self) -> Arc<LogSnapshot> {
        self.context
            .logs
            .lock()
            .expect("log store was not poisoned")
            .snapshot()
    }

    pub fn data_snapshot(&self) -> Arc<HistorySnapshot> {
        self.context
            .snapshots
            .lock()
            .expect("snapshot capture was not poisoned")
            .snapshot()
    }

    pub fn call_events(&self) -> mf_chat::CallEventCollector {
        self.context
            .calls
            .lock()
            .expect("call observations were not poisoned")
            .clone()
    }

    pub fn tool_metrics(&self) -> &mf_chat::ToolExecutionMetrics {
        &self.context.tools
    }

    pub fn apply_call_timings(&self, usages: &mut [mf_chat::CallUsage]) {
        self.context
            .calls
            .lock()
            .expect("call observations were not poisoned")
            .apply(usages);
    }

    pub fn calls_for_span(&self, trace: &[u8], span: &[u8]) -> Vec<mf_chat::CallUsage> {
        self.context
            .calls
            .lock()
            .expect("call observations were not poisoned")
            .usages_for_span(&hex(trace), &hex(span))
    }

    pub fn span_data(&self, trace_id: &[u8], span_id: &[u8]) -> SpanData {
        self.context
            .snapshots
            .lock()
            .expect("snapshot capture was not poisoned")
            .data(trace_id, span_id)
    }

    pub fn recent_data_snapshot(&self, window: Duration) -> HistorySnapshot {
        self.context
            .snapshots
            .lock()
            .expect("snapshot capture was not poisoned")
            .recent(window)
    }

    pub fn history_snapshot(&self, selected: Option<usize>, rows: usize) -> HistorySnapshot {
        self.context
            .snapshots
            .lock()
            .expect("snapshot capture was not poisoned")
            .view(selected, rows)
    }

    pub fn history_len(&self) -> usize {
        self.context
            .snapshots
            .lock()
            .expect("snapshot capture was not poisoned")
            .store
            .history()
            .len()
    }
}

async fn serve(
    listener: tokio::net::TcpListener,
    context: Arc<Context>,
    mut stopped: oneshot::Receiver<()>,
) {
    let permits = Arc::new(Semaphore::new(MAX_ACTIVE_CONNECTIONS));
    loop {
        tokio::select! {
            _ = &mut stopped => break,
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(connection) => connection,
                    Err(error) => {
                        note_error(&context, &format!("OTLP accept failed: {error}"));
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                    context.state.lock().expect("receiver state was not poisoned")
                        .record_observation_error("OTLP connection limit exceeded");
                    continue;
                };
                let shared = Arc::clone(&context);
                tokio::spawn(async move {
                    let _permit = permit;
                    let service = service_fn(move |request| handle(request, Arc::clone(&shared)));
                    let connection = http1::Builder::new().serve_connection(TokioIo::new(stream), service);
                    let _ = tokio::time::timeout(CONNECTION_LIFETIME, connection).await;
                });
            }
        }
    }
}

async fn handle(
    request: Request<Incoming>,
    context: Arc<Context>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let path = request.uri().path().to_owned();
    if request.method() != Method::POST {
        return Ok(response(StatusCode::METHOD_NOT_ALLOWED, "POST required"));
    }
    if path != "/v1/logs" && path != "/v1/traces" {
        return Ok(response(StatusCode::NOT_FOUND, "unknown OTLP path"));
    }
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !content_type
        .split(';')
        .next()
        .is_some_and(|value| value.trim() == "application/x-protobuf")
    {
        note_request_error(
            &context,
            &path,
            "OTLP request used an unsupported content type",
        );
        return Ok(response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "protobuf required",
        ));
    }
    if request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .is_some_and(|length| length > MAX_REQUEST_BYTES)
    {
        note_request_error(&context, &path, "OTLP request body exceeded the size limit");
        return Ok(response(StatusCode::PAYLOAD_TOO_LARGE, "request too large"));
    }
    let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
    let mut body = request.into_body();
    let mut bytes = Vec::new();
    loop {
        let frame = match tokio::time::timeout_at(deadline, body.frame()).await {
            Ok(Some(Ok(frame))) => frame,
            Ok(None) => break,
            Ok(Some(Err(_))) => {
                note_request_error(&context, &path, "invalid OTLP HTTP body");
                return Ok(response(StatusCode::BAD_REQUEST, "invalid HTTP body"));
            }
            Err(_) => {
                note_request_error(&context, &path, "OTLP request timed out");
                return Ok(response(StatusCode::REQUEST_TIMEOUT, "request timed out"));
            }
        };
        if let Ok(data) = frame.into_data() {
            if data.len() > MAX_REQUEST_BYTES.saturating_sub(bytes.len()) {
                note_request_error(&context, &path, "OTLP request body exceeded the size limit");
                return Ok(response(StatusCode::PAYLOAD_TOO_LARGE, "request too large"));
            }
            bytes.extend_from_slice(&data);
        }
    }
    let (kind, result) = if path == "/v1/logs" {
        (OtlpFrameKind::Logs, receive_logs(&bytes, &context))
    } else {
        (OtlpFrameKind::Traces, receive_traces(&bytes, &context))
    };
    if result.is_ok()
        && let Some(tap) = &context.tap
    {
        tap(kind, &bytes);
    }
    Ok(match result {
        Ok(()) => response(StatusCode::OK, ""),
        Err(error) => response(StatusCode::BAD_REQUEST, &error.to_string()),
    })
}

fn response(status: StatusCode, body: &str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(
            header::CONTENT_TYPE,
            if status == StatusCode::OK {
                "application/x-protobuf"
            } else {
                "text/plain"
            },
        )
        .body(Full::new(Bytes::copy_from_slice(body.as_bytes())))
        .expect("static HTTP response is valid")
}

fn receive_observation_event(record: LogRecord, context: &Context) -> Result<(), IngestError> {
    if string_attribute(&record.attributes, "mf.run.id") != Some(context.run_id.as_str())
        || string_attribute(&record.attributes, "mf.workflow.id")
            != Some(context.workflow_id.as_str())
        || !mf_chat::CallEventCollector::recognizes(&record.event_name)
    {
        return Ok(());
    }
    let trace_context = if record.trace_id.is_empty() && record.span_id.is_empty() {
        None
    } else {
        ensure!(
            record.trace_id.len() == 16 && record.span_id.len() == 8,
            InvalidSnafu {
                message: "invalid call event trace context",
            }
        );
        let trace = TraceContext {
            trace_id: hex(&record.trace_id),
            span_id: hex(&record.span_id),
            trace_flags: (record.flags & 0xff) as u8,
        };
        trace.validate()?;
        Some(trace)
    };
    let body = record.body.ok_or_else(|| {
        InvalidSnafu {
            message: "missing observation event payload",
        }
        .build()
    })?;
    let event = mf_telemetry::events::EventRecord {
        name: record.event_name,
        time_unix_nano: record.time_unix_nano,
        body: value(&body, 0)?,
        trace_context,
    };
    context
        .calls
        .lock()
        .expect("call observations were not poisoned")
        .observe(&event)?;
    if let Some(parent) = &context.parent_events {
        parent.observe(&event);
    }
    Ok(())
}

fn receive_logs(bytes: &[u8], context: &Context) -> Result<(), IngestError> {
    let request = ExportLogsServiceRequest::decode(bytes).inspect_err(|_| {
        note_error(context, "invalid OTLP logs protobuf");
    })?;
    let total = request
        .resource_logs
        .iter()
        .flat_map(|resource| &resource.scope_logs)
        .map(|scope| scope.log_records.len())
        .fold(0usize, usize::saturating_add);
    if total > MAX_RECORDS_PER_REQUEST {
        let related = request
            .resource_logs
            .iter()
            .flat_map(|resource| &resource.scope_logs)
            .filter(|scope| {
                scope.scope.as_ref().map(|scope| scope.name.as_str()) == Some(INSTRUMENTATION_SCOPE)
            })
            .flat_map(|scope| &scope.log_records)
            .filter(|record| {
                string_attribute(&record.attributes, "mf.run.id") == Some(context.run_id.as_str())
                    && string_attribute(&record.attributes, "mf.workflow.id")
                        == Some(context.workflow_id.as_str())
            })
            .count();
        if related != 0 {
            context
                .state
                .lock()
                .expect("receiver state was not poisoned")
                .record_local_lifecycle_drop(
                    related as u64,
                    "OTLP log record count exceeded the limit",
                );
        }
        return InvalidSnafu {
            message: "too many log records".to_owned(),
        }
        .fail();
    }
    let mut rejected = false;
    for resource in request.resource_logs {
        let resource_attributes = resource.resource.map(Arc::new);
        for scope in resource.scope_logs {
            let instrumentation = scope.scope.map(Arc::new);
            let scope_name = instrumentation.as_ref().map(|scope| scope.name.as_str());
            for record in scope.log_records {
                if string_attribute(&record.attributes, "mf.run.id")
                    == Some(context.run_id.as_str())
                    && string_attribute(&record.attributes, "mf.workflow.id")
                        == Some(context.workflow_id.as_str())
                {
                    context
                        .logs
                        .lock()
                        .expect("log store was not poisoned")
                        .admit(
                            record.clone(),
                            resource_attributes.clone(),
                            instrumentation.clone(),
                        );
                }
                if !matches!(
                    scope_name,
                    Some(
                        INSTRUMENTATION_SCOPE
                            | mf_telemetry::snapshot::SCOPE
                            | mf_telemetry::events::SCOPE
                            | mf_telemetry::iteration::SCOPE
                    )
                ) {
                    continue;
                }
                let result = if scope_name == Some(mf_telemetry::iteration::SCOPE) {
                    receive_iteration(record, context)
                        .inspect_err(|_| note_error(context, "invalid iteration detail record"))
                } else if scope_name == Some(mf_telemetry::events::SCOPE) {
                    receive_observation_event(record, context)
                } else if scope_name == Some(mf_telemetry::snapshot::SCOPE) {
                    receive_snapshot(record, context)
                } else {
                    receive_log(record, context)
                };
                if let Err(error) = result {
                    rejected = true;
                    context
                        .state
                        .lock()
                        .expect("receiver state was not poisoned")
                        .record_diagnostic(&error.to_string());
                }
            }
        }
    }
    if rejected {
        InvalidSnafu {
            message: "one or more observation records were rejected".to_owned(),
        }
        .fail()
    } else {
        Ok(())
    }
}

fn receive_snapshot(record: LogRecord, context: &Context) -> Result<(), IngestError> {
    let run = string_attribute(&record.attributes, "mf.run.id");
    let workflow = string_attribute(&record.attributes, "mf.workflow.id");
    if let (Some(run), Some(workflow)) = (run, workflow) {
        if run != context.run_id || workflow != context.workflow_id.as_str() {
            return Ok(());
        }
    } else {
        let message = "snapshot record omitted session identity";
        context
            .snapshots
            .lock()
            .expect("snapshot capture was not poisoned")
            .fail(message);
        return InvalidSnafu {
            message: message.to_owned(),
        }
        .fail();
    }
    context
        .snapshots
        .lock()
        .expect("snapshot capture was not poisoned")
        .admit_with(record, |scope, node| {
            context
                .tools
                .observe_snapshot(context.run, scope, &node.inputs);
            if let Some(subagents) = &context.subagents {
                subagents.observe_snapshot(scope, node);
            }
        })?;
    Ok(())
}

fn receive_iteration(record: LogRecord, context: &Context) -> Result<(), IngestError> {
    use mf_telemetry::{
        Count,
        event::{Failure, NodeIdentity, Outcome},
    };
    if string_attribute(&record.attributes, "mf.run.id") != Some(context.run_id.as_str())
        || string_attribute(&record.attributes, "mf.workflow.id")
            != Some(context.workflow_id.as_str())
    {
        return Ok(());
    }
    // Extended contexts keep runtime scopes separate from definition location.
    let (iteration, body_scope) = if let Some(encoded) = string_attribute(
        &record.attributes,
        mf_telemetry::iteration::DETAIL_CONTEXT_ATTRIBUTE,
    ) {
        ensure!(
            string_attribute(
                &record.attributes,
                mf_telemetry::iteration::CONTEXT_ATTRIBUTE
            )
            .is_none()
                && record
                    .attributes
                    .iter()
                    .any(|attribute| attribute.key == "mf.schema.version"
                        && attribute.value.as_ref().is_some_and(|value| matches!(
                            value.value,
                            Some(any_value::Value::IntValue(2))
                        ))),
            InvalidSnafu {
                message: "extended iteration context requires schema 2 without a legacy context"
                    .to_owned()
            }
        );
        let detail = mf_telemetry::iteration::IterationDetailContext::from_json(encoded)?;
        (detail.context, detail.body_scope)
    } else if let Some(encoded) = string_attribute(
        &record.attributes,
        mf_telemetry::iteration::CONTEXT_ATTRIBUTE,
    ) {
        (
            mf_telemetry::iteration::IterationContext::from_json(encoded)?,
            Vec::new(),
        )
    } else {
        // Older detail records remain logs without guessed invocation identity.
        return Ok(());
    };
    let mut attributes = Map::new();
    for attribute in &record.attributes {
        let item = attribute.value.as_ref().ok_or_else(|| {
            InvalidSnafu {
                message: "missing iteration attribute value".to_owned(),
            }
            .build()
        })?;
        ensure!(
            attributes
                .insert(attribute.key.clone(), value(item, 0)?)
                .is_none(),
            InvalidSnafu {
                message: "duplicate iteration attribute key".to_owned()
            }
        );
    }
    ensure!(
        attributes.get("mf.iteration.id").and_then(Value::as_str)
            == iteration.iteration_path.last().map(String::as_str)
            && attributes.get("mf.iteration.index").and_then(Value::as_i64)
                == Some(iteration.index.get()),
        InvalidSnafu {
            message: "iteration context disagrees with log attributes".to_owned()
        }
    );
    let required = |key: &str| {
        attributes.get(key).cloned().ok_or_else(|| {
            InvalidSnafu {
                message: format!("missing iteration attribute {key}"),
            }
            .build()
        })
    };
    let duration = attributes
        .get("mf.duration.ns")
        .map(|value| -> Result<Count, IngestError> { Ok(serde_json::from_value(value.clone())?) })
        .transpose()?;
    let strings = |key: &str| -> Result<Vec<String>, IngestError> {
        Ok(serde_json::from_value(
            attributes
                .get(key)
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new())),
        )?)
    };
    let node = || -> Result<NodeIdentity, IngestError> {
        Ok(NodeIdentity {
            id: serde_json::from_value(required("mf.node.id")?)?,
            kind: serde_json::from_value(required("mf.node.kind")?)?,
            path: body_scope.clone(),
        })
    };
    let outcome =
        || -> Result<Outcome, IngestError> { Ok(serde_json::from_value(required("mf.outcome")?)?) };
    let event = match record.event_name.as_str() {
        "mf.iteration.finished" => IterationEvent::InvocationFinished,
        "mf.iteration.item.started" => IterationEvent::ItemStarted,
        "mf.iteration.item.finished" => IterationEvent::ItemFinished {
            outcome: outcome()?,
            duration_ns: duration,
        },
        "mf.iteration.node.started" => IterationEvent::NodeStarted {
            node: node()?,
            selected_inputs: serde_json::from_value(
                attributes
                    .get("mf.input.selections")
                    .cloned()
                    .unwrap_or_else(|| Value::Array(Vec::new())),
            )?,
        },
        "mf.iteration.node.finished" => {
            let outcome = outcome()?;
            let failure = if outcome == Outcome::Failed {
                Some(Failure {
                    phase: serde_json::from_value(required("mf.failure.phase")?)?,
                    message: serde_json::from_value(required("mf.failure.message")?)?,
                })
            } else {
                None
            };
            IterationEvent::NodeFinished {
                node: node()?,
                outcome,
                duration_ns: duration,
                produced_ports: strings("mf.produced.ports")?,
                skipped_ports: strings("mf.skipped.ports")?,
                failure,
            }
        }
        "mf.iteration.node.skipped" => IterationEvent::NodeSkipped {
            node: node()?,
            causes: serde_json::from_value(required("mf.skip.causes")?)?,
            skipped_ports: strings("mf.skipped.ports")?,
        },
        _ => return Ok(()),
    };
    let correlation = if record.trace_id.is_empty() && record.span_id.is_empty() {
        None
    } else {
        ensure!(
            record.trace_id.len() == 16 && record.span_id.len() == 8,
            InvalidSnafu {
                message: "invalid iteration trace context".to_owned()
            }
        );
        Some((record.trace_id, record.span_id))
    };
    let record = IterationRecord {
        context: iteration,
        event,
        correlation,
    };
    let admission = context
        .state
        .lock()
        .expect("receiver state was not poisoned")
        .apply_iteration(record.clone())?;
    observe_tools(
        context,
        LocalRecord::Iteration(context.run, &record),
        admission,
    );
    Ok(())
}

fn receive_log(record: LogRecord, context: &Context) -> Result<(), IngestError> {
    let run = string_attribute(&record.attributes, "mf.run.id");
    let workflow = string_attribute(&record.attributes, "mf.workflow.id");
    if run != Some(context.run_id.as_str()) || workflow != Some(context.workflow_id.as_str()) {
        if run.is_some() && workflow.is_some() {
            context
                .state
                .lock()
                .expect("receiver state was not poisoned")
                .record_diagnostic("ignored lifecycle record from another session");
            return Ok(());
        }
        note_error(context, "lifecycle record omitted session identity");
        return InvalidSnafu {
            message: "missing lifecycle session identity".to_owned(),
        }
        .fail();
    }
    let attributes = lifecycle_attributes(&record.attributes).inspect_err(|_| {
        note_error(context, "lifecycle record has invalid attributes");
    })?;
    let body = record.body.as_ref().ok_or_else(|| {
        context
            .state
            .lock()
            .expect("receiver state was not poisoned")
            .record_local_lifecycle_drop(1, "missing lifecycle body");
        InvalidSnafu {
            message: "missing lifecycle body".to_owned(),
        }
        .build()
    })?;
    let body = value(body, 0).inspect_err(|_| {
        context
            .state
            .lock()
            .expect("receiver state was not poisoned")
            .record_local_lifecycle_drop(1, "invalid lifecycle body");
    })?;
    let trace_context = if record.trace_id.is_empty() && record.span_id.is_empty() {
        None
    } else {
        if record.trace_id.len() != 16 || record.span_id.len() != 8 {
            context
                .state
                .lock()
                .expect("receiver state was not poisoned")
                .record_local_lifecycle_drop(1, "invalid lifecycle trace context");
            return InvalidSnafu {
                message: "invalid lifecycle trace context".to_owned(),
            }
            .fail();
        }
        Some(TraceContext {
            trace_id: hex(&record.trace_id),
            span_id: hex(&record.span_id),
            trace_flags: (record.flags & 0xff) as u8,
        })
    };
    let correlation = trace_context
        .as_ref()
        .map(|_| (record.trace_id.clone(), record.span_id.clone()));
    let wire = WireRecord {
        scope: INSTRUMENTATION_SCOPE.into(),
        event_name: record.event_name,
        time_unix_nano: record.time_unix_nano,
        trace_context,
        attributes,
        body,
    };
    let schema_version = wire
        .attributes
        .get("mf.schema.version")
        .and_then(Value::as_i64);
    {
        let mut state = context
            .state
            .lock()
            .expect("receiver state was not poisoned");
        if schema_version != Some(state.expected_event_schema_version()) {
            state.record_local_lifecycle_drop(1, "event schema and description versions disagree");
            return InvalidSnafu {
                message: "event schema and description versions disagree".to_owned(),
            }
            .fail();
        }
    }
    let admission = (|| -> Result<Admission, IngestError> {
        if matches!(
            schema_version,
            Some(
                mf_telemetry::STREAM_EVENT_SCHEMA_VERSION
                    | mf_telemetry::FLOW_STREAM_EVENT_SCHEMA_VERSION
            )
        ) {
            let event = mf_telemetry::stream::StreamRecord::decode(&wire)?;
            let admission = context
                .state
                .lock()
                .expect("receiver state was not poisoned")
                .apply_stream_observed(event.clone(), correlation)?;
            observe_tools(context, LocalRecord::Stream(&event), admission);
            Ok(admission)
        } else {
            let event = wire.decode()?;
            let admission = context
                .state
                .lock()
                .expect("receiver state was not poisoned")
                .apply_observed(event.clone(), correlation)?;
            observe_tools(context, LocalRecord::Finite(&event), admission);
            Ok(admission)
        }
    })()
    .inspect_err(|error| {
        if !matches!(
            error,
            IngestError::State {
                source: StateError::Event { .. } | StateError::InvalidEvent { .. }
            }
        ) {
            context
                .state
                .lock()
                .expect("receiver state was not poisoned")
                .record_local_lifecycle_drop(
                    1,
                    "lifecycle schema or transport admission rejected a record",
                );
        }
    })?;
    let _ = admission;
    Ok(())
}

fn observe_tools(context: &Context, record: LocalRecord<'_>, admission: Admission) {
    if admission != Admission::Duplicate {
        context
            .tools
            .observe(record, admission == Admission::Conflict);
    }
}

fn receive_traces(bytes: &[u8], context: &Context) -> Result<(), IngestError> {
    let request = ExportTraceServiceRequest::decode(bytes).inspect_err(|_| {
        context
            .state
            .lock()
            .expect("receiver state was not poisoned")
            .record_local_trace_drop(1, "invalid OTLP traces protobuf");
    })?;
    let total = request
        .resource_spans
        .iter()
        .flat_map(|resource| &resource.scope_spans)
        .map(|scope| scope.spans.len())
        .fold(0usize, usize::saturating_add);
    if total > MAX_RECORDS_PER_REQUEST {
        let related = request
            .resource_spans
            .iter()
            .flat_map(|resource| &resource.scope_spans)
            .flat_map(|scope| &scope.spans)
            .filter(|span| {
                string_attribute(&span.attributes, "mf.run.id") == Some(context.run_id.as_str())
                    && string_attribute(&span.attributes, "mf.workflow.id")
                        == Some(context.workflow_id.as_str())
            })
            .count();
        if related != 0 {
            context
                .state
                .lock()
                .expect("receiver state was not poisoned")
                .record_local_trace_drop(related as u64, "OTLP span count exceeded the limit");
        }
        return InvalidSnafu {
            message: "too many spans".to_owned(),
        }
        .fail();
    }
    let mut rejected = false;
    for resource in request.resource_spans {
        let resource_attributes = resource.resource.map(Arc::new);
        for scope in resource.scope_spans {
            let instrumentation = scope.scope.map(Arc::new);
            for span in scope.spans {
                let run = string_attribute(&span.attributes, "mf.run.id");
                let workflow = string_attribute(&span.attributes, "mf.workflow.id");
                if run != Some(context.run_id.as_str())
                    || workflow != Some(context.workflow_id.as_str())
                {
                    context
                        .state
                        .lock()
                        .expect("receiver state was not poisoned")
                        .record_diagnostic("ignored trace span from another session");
                    continue;
                }
                if span.trace_id.len() != 16
                    || span.span_id.len() != 8
                    || span.trace_id.iter().all(|byte| *byte == 0)
                    || span.span_id.iter().all(|byte| *byte == 0)
                    || (!span.parent_span_id.is_empty() && span.parent_span_id.len() != 8)
                    || span.end_time_unix_nano < span.start_time_unix_nano
                {
                    context
                        .state
                        .lock()
                        .expect("receiver state was not poisoned")
                        .record_local_trace_drop(1, "invalid trace span identity or timestamps");
                    rejected = true;
                } else {
                    context
                        .state
                        .lock()
                        .expect("receiver state was not poisoned")
                        .record_trace_span();
                    let retained = context
                        .traces
                        .lock()
                        .expect("trace store was not poisoned")
                        .admit(TraceSpan {
                            span,
                            resource: resource_attributes.clone(),
                            scope: instrumentation.clone(),
                        });
                    if !retained {
                        context
                            .state
                            .lock()
                            .expect("receiver state was not poisoned")
                            .record_local_trace_drop(1, "trace retention limit exceeded");
                    }
                }
            }
        }
    }
    if rejected {
        InvalidSnafu {
            message: "one or more spans were rejected".to_owned(),
        }
        .fail()
    } else {
        Ok(())
    }
}

fn note_error(context: &Context, message: &str) {
    context
        .state
        .lock()
        .expect("receiver state was not poisoned")
        .record_observation_error(message);
}

fn note_request_error(context: &Context, path: &str, message: &str) {
    let mut state = context
        .state
        .lock()
        .expect("receiver state was not poisoned");
    if path == "/v1/traces" {
        state.record_local_trace_drop(1, message);
    } else {
        state.record_observation_error(message);
    }
}

fn string_attribute<'a>(attributes: &'a [KeyValue], name: &str) -> Option<&'a str> {
    attributes
        .iter()
        .find(|attribute| attribute.key == name)
        .and_then(|attribute| attribute.value.as_ref())
        .and_then(|value| value.value.as_ref())
        .and_then(|value| match value {
            any_value::Value::StringValue(value) => Some(value.as_str()),
            _ => None,
        })
}

fn lifecycle_attributes(attributes: &[KeyValue]) -> Result<Map<String, Value>, IngestError> {
    let mut result = Map::new();
    for attribute in attributes {
        if !matches!(
            attribute.key.as_str(),
            "mf.schema.version"
                | "mf.workflow.id"
                | "mf.run.id"
                | "mf.event.sequence"
                | "mf.node.id"
                | "mf.node.kind"
                | "mf.outcome"
                | "mf.failure.phase"
        ) {
            continue;
        }
        let item = attribute.value.as_ref().ok_or_else(|| {
            InvalidSnafu {
                message: "missing OTLP attribute value".to_owned(),
            }
            .build()
        })?;
        if result
            .insert(attribute.key.clone(), value(item, 0)?)
            .is_some()
        {
            return InvalidSnafu {
                message: "duplicate lifecycle attribute key".to_owned(),
            }
            .fail();
        }
    }
    Ok(result)
}

fn value(input: &AnyValue, depth: usize) -> Result<Value, IngestError> {
    if depth > MAX_VALUE_DEPTH {
        return InvalidSnafu {
            message: "OTLP value exceeded nesting limit".to_owned(),
        }
        .fail();
    }
    match input.value.as_ref().ok_or_else(|| {
        InvalidSnafu {
            message: "missing OTLP value".to_owned(),
        }
        .build()
    })? {
        any_value::Value::StringValue(value) => Ok(Value::String(value.clone())),
        any_value::Value::BoolValue(value) => Ok(Value::Bool(*value)),
        any_value::Value::IntValue(value) => Ok(Value::Number((*value).into())),
        any_value::Value::ArrayValue(values) => {
            if values.values.len() > MAX_COLLECTION_ITEMS {
                return InvalidSnafu {
                    message: "OTLP array exceeded item limit".to_owned(),
                }
                .fail();
            }
            values
                .values
                .iter()
                .map(|item| value(item, depth + 1))
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Array)
        }
        any_value::Value::KvlistValue(values) => {
            if values.values.len() > MAX_COLLECTION_ITEMS {
                return InvalidSnafu {
                    message: "OTLP map exceeded item limit".to_owned(),
                }
                .fail();
            }
            let mut map = Map::new();
            for item in &values.values {
                if item.key.is_empty() {
                    return InvalidSnafu {
                        message: "empty OTLP map key".to_owned(),
                    }
                    .fail();
                }
                let entry = item.value.as_ref().ok_or_else(|| {
                    InvalidSnafu {
                        message: "missing OTLP map value".to_owned(),
                    }
                    .build()
                })?;
                if map
                    .insert(item.key.clone(), value(entry, depth + 1)?)
                    .is_some()
                {
                    return InvalidSnafu {
                        message: "duplicate OTLP map key".to_owned(),
                    }
                    .fail();
                }
            }
            Ok(Value::Object(map))
        }
        _ => InvalidSnafu {
            message: "unsupported OTLP value type for lifecycle metadata".to_owned(),
        }
        .fail(),
    }
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(DIGITS[(byte >> 4) as usize] as char);
        output.push(DIGITS[(byte & 0xf) as usize] as char);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_description() -> WorkflowDescription {
        serde_json::from_value(serde_json::json!({
            "version": "2026-09-29",
            "workflow_id": format!("sha256:{}", "a".repeat(64)),
            "nodes": [{"id": "step", "kind": "fixture.task"}],
            "data_edges": [],
            "control_edges": [],
            "execution_order": ["step"]
        }))
        .unwrap()
    }

    #[test]
    fn observation_reader_ingest_protobuf_handles_valid_and_invalid_payloads() {
        let reader = ObservationReader::detached(minimal_description(), RunId::new()).unwrap();

        assert!(reader.ingest_logs_protobuf(&[]).is_ok());
        assert!(reader.ingest_traces_protobuf(&[]).is_ok());

        // Truncated varint header triggers protobuf decode failure on both endpoints.
        let log_err = reader.ingest_logs_protobuf(&[0x08]).unwrap_err();
        assert!(matches!(log_err, ReceiverError::Ingest { .. }));

        let trace_err = reader.ingest_traces_protobuf(&[0x08]).unwrap_err();
        assert!(matches!(trace_err, ReceiverError::Ingest { .. }));

        let snapshot = reader.snapshot();
        assert!(snapshot.observation.errors >= 1);

        reader.finish_with_interruption(true);
    }
}
