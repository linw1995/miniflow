//! Multiplexed Unix-socket client, local actor launcher, and runtime proxies for all 4 node contracts.

use super::{
    ACTOR_DIR_ENV, ACTOR_HUB_ENV, ActorBinding, ActorContextRefs, ActorError, ActorEvent,
    ActorExecutorKind, ActorHubGrant, ActorRequest, ActorRequestPayload, ActorResponse,
    ActorResponsePayload, ActorTraceContext, BinaryNotFoundSnafu, CodecSnafu, DisconnectedSnafu,
    KindCapability, MAX_ACTOR_CONTROL_FRAME, MAX_ACTOR_DATA_FRAME, ProtocolSnafu,
    SerializedNodeMetadata, StartupSnafu, TransportSnafu,
    transport::{configure_socket, read_frame, write_frame},
};
use crate::{
    ContextReference, ContextValue, Emitter, EventContext, EventEffects, EventEmission, EventNode,
    ExecutionContext, Inputs, NodeBuildError, NodeEvent, NodeExecution, NodeExecutionError,
    NodeRegistry, NodeResult, PreparedNode, StreamCancellation, StreamNode, TaskNode,
    TaskStreamNode, callback::WireValues, registry::DynamicNodeProvider,
};
use serde_json::Value;
use snafu::{ResultExt, ensure};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    io::BufReader,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt, net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_RETRY_DELAY: Duration = Duration::from_millis(10);
const RECV_POLL_TICK: Duration = Duration::from_millis(50);

struct ConnectionInner {
    writer: Mutex<UnixStream>,
    next_request_id: AtomicU64,
    pending: Mutex<HashMap<u64, mpsc::Sender<ActorResponsePayload>>>,
    closed: StreamCancellation,
    reader: Mutex<Option<JoinHandle<()>>>,
}

/// Multiplexed connection to one running Node Actor process.
#[derive(Clone)]
pub struct ActorConnection {
    inner: Arc<ConnectionInner>,
}

impl std::fmt::Debug for ActorConnection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ActorConnection")
    }
}

impl ActorConnection {
    pub fn connect(socket_path: &Path) -> Result<Self, ActorError> {
        let stream = UnixStream::connect(socket_path).context(TransportSnafu)?;
        Self::from_stream(stream)
    }

    pub fn from_stream(stream: UnixStream) -> Result<Self, ActorError> {
        configure_socket(&stream)?;
        let reader_stream = stream.try_clone().context(TransportSnafu)?;
        let inner = Arc::new(ConnectionInner {
            writer: Mutex::new(stream),
            next_request_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            closed: StreamCancellation::default(),
            reader: Mutex::new(None),
        });
        let reader_inner = Arc::clone(&inner);
        let handle = thread::Builder::new()
            .name("mf-actor-client".into())
            .spawn(move || reader_loop(reader_stream, reader_inner))
            .context(TransportSnafu)?;
        *inner.reader.lock().unwrap() = Some(handle);
        Ok(Self { inner })
    }

    fn send_one_way(&self, payload: ActorRequestPayload, limit: usize) -> Result<(), ActorError> {
        let request_id = self.inner.next_request_id.fetch_add(1, Ordering::Relaxed);
        let request = ActorRequest {
            request_id,
            payload,
        };
        let mut writer = self.inner.writer.lock().unwrap();
        write_frame(&mut writer, &request, limit, None)
    }

    fn start_request(
        &self,
        payload: ActorRequestPayload,
        limit: usize,
        cancel: Option<&StreamCancellation>,
    ) -> Result<(u64, mpsc::Receiver<ActorResponsePayload>), ActorError> {
        if let Some(error) = self.inner.closed.failure() {
            return Err(error.into());
        }
        let request_id = self.inner.next_request_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.inner.pending.lock().unwrap().insert(request_id, tx);
        let request = ActorRequest {
            request_id,
            payload,
        };
        let send_result = {
            let mut writer = self.inner.writer.lock().unwrap();
            write_frame(&mut writer, &request, limit, cancel)
        };
        if let Err(error) = send_result {
            self.inner.pending.lock().unwrap().remove(&request_id);
            return Err(error);
        }
        Ok((request_id, rx))
    }

    fn recv_response(
        &self,
        request_id: u64,
        rx: &mpsc::Receiver<ActorResponsePayload>,
        cancel: Option<&StreamCancellation>,
    ) -> Result<ActorResponsePayload, ActorError> {
        loop {
            if let Some(cancel) = cancel
                && let Some(error) = cancel.failure()
            {
                let _ = self.send_one_way(
                    ActorRequestPayload::Cancel {
                        target_request_id: request_id,
                    },
                    MAX_ACTOR_CONTROL_FRAME,
                );
                self.inner.pending.lock().unwrap().remove(&request_id);
                return Err(error.into());
            }
            match rx.recv_timeout(RECV_POLL_TICK) {
                Ok(payload) => return Ok(payload),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.inner.pending.lock().unwrap().remove(&request_id);
                    return DisconnectedSnafu.fail();
                }
            }
        }
    }

    fn finish_request(&self, request_id: u64) {
        self.inner.pending.lock().unwrap().remove(&request_id);
    }

    pub fn health(&self) -> Result<(), ActorError> {
        let (id, rx) = self.start_request(
            ActorRequestPayload::Health {},
            MAX_ACTOR_CONTROL_FRAME,
            None,
        )?;
        let reply = self.recv_response(id, &rx, None);
        self.finish_request(id);
        match reply? {
            ActorResponsePayload::Ok {} => Ok(()),
            ActorResponsePayload::Error { error } => Err(ActorError::Remote {
                kind: error.kind,
                message: error.message,
            }),
            _ => ProtocolSnafu {
                reason: "unexpected response to Health".to_owned(),
            }
            .fail(),
        }
    }

    pub fn shutdown(&self) -> Result<(), ActorError> {
        let (id, rx) = self.start_request(
            ActorRequestPayload::Shutdown {},
            MAX_ACTOR_CONTROL_FRAME,
            None,
        )?;
        let reply = self.recv_response(id, &rx, None);
        self.finish_request(id);
        match reply? {
            ActorResponsePayload::Ok {} => Ok(()),
            ActorResponsePayload::Error { error } => Err(ActorError::Remote {
                kind: error.kind,
                message: error.message,
            }),
            _ => ProtocolSnafu {
                reason: "unexpected response to Shutdown".to_owned(),
            }
            .fail(),
        }
    }

    pub fn describe(&self) -> Result<(String, Vec<KindCapability>), ActorError> {
        let (id, rx) = self.start_request(
            ActorRequestPayload::Describe {},
            MAX_ACTOR_CONTROL_FRAME,
            None,
        )?;
        let reply = self.recv_response(id, &rx, None);
        self.finish_request(id);
        match reply? {
            ActorResponsePayload::DescribeReply {
                runtime_version,
                kinds,
            } => Ok((runtime_version, kinds)),
            ActorResponsePayload::Error { error } => Err(ActorError::Remote {
                kind: error.kind,
                message: error.message,
            }),
            _ => ProtocolSnafu {
                reason: "unexpected response to Describe".to_owned(),
            }
            .fail(),
        }
    }

    pub fn prepare(
        &self,
        kind: &str,
        config: Value,
        instantiate: bool,
    ) -> Result<PreparedActorReply, NodeBuildError> {
        let (id, rx) = self
            .start_request(
                ActorRequestPayload::Prepare {
                    kind: kind.to_owned(),
                    config,
                    instantiate,
                },
                MAX_ACTOR_CONTROL_FRAME,
                None,
            )
            .map_err(Box::<dyn std::error::Error + Send + Sync>::from)?;
        let reply = self.recv_response(id, &rx, None);
        self.finish_request(id);
        match reply.map_err(Box::<dyn std::error::Error + Send + Sync>::from)? {
            ActorResponsePayload::PrepareReply {
                metadata,
                executor_kind,
                supports_success_dependencies,
                instance_id,
                buffered_items,
            } => Ok(PreparedActorReply {
                metadata,
                executor_kind,
                supports_success_dependencies,
                instance_id,
                buffered_items,
            }),
            ActorResponsePayload::Error { error } => Err(error.into_build_error()),
            _ => Err(Box::<dyn std::error::Error + Send + Sync>::from(
                ProtocolSnafu {
                    reason: format!("unexpected response to Prepare for `{kind}`"),
                }
                .build(),
            )
            .into()),
        }
    }

    pub fn close_instance(&self, instance_id: u64) {
        if instance_id == 0 || self.inner.closed.failure().is_some() {
            return;
        }
        let _ = self.send_one_way(
            ActorRequestPayload::CloseInstance { instance_id },
            MAX_ACTOR_CONTROL_FRAME,
        );
    }

    pub fn close_transport(&self) {
        self.inner.closed.cancel(
            crate::StreamExecutionSnafu {
                message: "actor client closed".to_owned(),
            }
            .build(),
        );
        if let Ok(writer) = self.inner.writer.lock() {
            let _ = writer.shutdown(std::net::Shutdown::Both);
        }
        if let Some(handle) = self.inner.reader.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

pub struct PreparedActorReply {
    pub metadata: SerializedNodeMetadata,
    pub executor_kind: ActorExecutorKind,
    pub supports_success_dependencies: bool,
    pub instance_id: Option<u64>,
    pub buffered_items: Option<usize>,
}

fn reader_loop(stream: UnixStream, inner: Arc<ConnectionInner>) {
    let mut reader = BufReader::new(stream);
    while let Ok(Some(response)) =
        read_frame::<ActorResponse>(&mut reader, MAX_ACTOR_DATA_FRAME, Some(&inner.closed))
    {
        let sender = inner
            .pending
            .lock()
            .unwrap()
            .get(&response.request_id)
            .cloned();
        if let Some(tx) = sender {
            let _ = tx.send(response.payload);
        }
    }
    inner.closed.cancel(
        crate::StreamExecutionSnafu {
            message: "actor connection closed".to_owned(),
        }
        .build(),
    );
    inner.pending.lock().unwrap().clear();
}

fn extract_context_refs(
    context: &ExecutionContext,
    refs: &[ContextReference],
) -> Result<ActorContextRefs, NodeExecutionError> {
    if refs.is_empty() {
        return Ok(ActorContextRefs::default());
    }
    let mut values = BTreeMap::new();
    let mut skipped = BTreeSet::new();
    for reference in refs {
        if values.contains_key(&reference.output) || skipped.contains(&reference.output) {
            continue;
        }
        match context.output(&reference.output) {
            Ok(ContextValue::Value(value)) => {
                values.insert(reference.output.clone(), value.clone());
            }
            Ok(ContextValue::Skipped) => {
                skipped.insert(reference.output.clone());
            }
            Err(_) => {
                // Leave unavailable optional references omitted; ConfigTemplate will report missing.
            }
        }
    }
    Ok(ActorContextRefs {
        values: WireValues::encode(&values),
        skipped,
    })
}

fn map_actor_error(error: ActorError) -> NodeExecutionError {
    match error {
        ActorError::Stream { source } => source.into(),
        ActorError::Remote { kind, message } => {
            super::ActorErrorPayload { kind, message }.into_execution_error()
        }
        other => crate::NodeExecutionFailedSnafu {
            message: other.to_string(),
        }
        .build(),
    }
}

struct InstanceGuard {
    conn: ActorConnection,
    instance_id: u64,
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        self.conn.close_instance(self.instance_id);
    }
}

struct ActorTaskProxy {
    guard: InstanceGuard,
    supports_success_dependencies: bool,
    context_references: Vec<ContextReference>,
}

impl TaskNode for ActorTaskProxy {
    fn supports_success_dependencies(&self) -> bool {
        self.supports_success_dependencies
    }

    fn execute(
        &self,
        inputs: Inputs,
        ctx: &mut ExecutionContext,
    ) -> Result<NodeResult, NodeExecutionError> {
        let context_refs = extract_context_refs(ctx, &self.context_references)?;
        let cancel = ctx.cancellation();
        let (request_id, rx) = self
            .guard
            .conn
            .start_request(
                ActorRequestPayload::InvokeTask {
                    instance_id: self.guard.instance_id,
                    inputs: WireValues::encode(&inputs),
                    context_refs,
                    trace: ActorTraceContext::default(),
                },
                MAX_ACTOR_DATA_FRAME,
                Some(&cancel),
            )
            .map_err(map_actor_error)?;
        let reply = self
            .guard
            .conn
            .recv_response(request_id, &rx, Some(&cancel));
        self.guard.conn.finish_request(request_id);
        match reply.map_err(map_actor_error)? {
            ActorResponsePayload::TaskResult { result } => result.decode().map_err(map_actor_error),
            ActorResponsePayload::Error { error } => Err(error.into_execution_error()),
            _ => Err(crate::NodeExecutionFailedSnafu {
                message: "unexpected actor response to InvokeTask".to_owned(),
            }
            .build()),
        }
    }
}

struct ActorTaskStreamProxy {
    guard: InstanceGuard,
    supports_success_dependencies: bool,
    context_references: Vec<ContextReference>,
}

impl TaskStreamNode for ActorTaskStreamProxy {
    fn supports_success_dependencies(&self) -> bool {
        self.supports_success_dependencies
    }

    fn execute(
        &self,
        inputs: Inputs,
        context: &mut ExecutionContext,
        emitter: &mut Emitter<'_>,
    ) -> Result<NodeResult, NodeExecutionError> {
        let context_refs = extract_context_refs(context, &self.context_references)?;
        let cancel = context.cancellation();
        let (request_id, rx) = self
            .guard
            .conn
            .start_request(
                ActorRequestPayload::InvokeTaskStream {
                    instance_id: self.guard.instance_id,
                    inputs: WireValues::encode(&inputs),
                    context_refs,
                    emit_connected: emitter.is_connected(),
                    trace: ActorTraceContext::default(),
                },
                MAX_ACTOR_DATA_FRAME,
                Some(&cancel),
            )
            .map_err(map_actor_error)?;
        let outcome = loop {
            let reply = match self
                .guard
                .conn
                .recv_response(request_id, &rx, Some(&cancel))
            {
                Ok(reply) => reply,
                Err(error) => break Err(map_actor_error(error)),
            };
            match reply {
                ActorResponsePayload::Emit { seq, result } => {
                    let decoded = match result.decode() {
                        Ok(decoded) => decoded,
                        Err(error) => {
                            let _ = self.guard.conn.send_one_way(
                                ActorRequestPayload::Cancel {
                                    target_request_id: request_id,
                                },
                                MAX_ACTOR_CONTROL_FRAME,
                            );
                            break Err(map_actor_error(error));
                        }
                    };
                    if let Err(error) = emitter.send(decoded) {
                        let _ = self.guard.conn.send_one_way(
                            ActorRequestPayload::Cancel {
                                target_request_id: request_id,
                            },
                            MAX_ACTOR_CONTROL_FRAME,
                        );
                        break Err(error);
                    }
                    if let Err(error) = self.guard.conn.send_one_way(
                        ActorRequestPayload::EmitAck {
                            target_request_id: request_id,
                            seq,
                        },
                        MAX_ACTOR_CONTROL_FRAME,
                    ) {
                        break Err(map_actor_error(error));
                    }
                }
                ActorResponsePayload::TaskResult { result } => {
                    break result.decode().map_err(map_actor_error);
                }
                ActorResponsePayload::Error { error } => {
                    break Err(error.into_execution_error());
                }
                _ => {
                    break Err(crate::NodeExecutionFailedSnafu {
                        message: "unexpected actor response to InvokeTaskStream".to_owned(),
                    }
                    .build());
                }
            }
        };
        self.guard.conn.finish_request(request_id);
        outcome
    }
}

struct ActorEventProxy {
    guard: InstanceGuard,
    context_references: Vec<ContextReference>,
    buffered_items: Option<usize>,
}

impl EventNode for ActorEventProxy {
    fn on_event(
        &mut self,
        event: NodeEvent,
        context: &EventContext<'_>,
    ) -> Result<EventEffects, NodeExecutionError> {
        let cancel = context
            .input
            .map(ExecutionContext::cancellation)
            .unwrap_or_default();
        let actor_event = match event {
            NodeEvent::Input(inputs) => {
                let context_refs = match context.input {
                    Some(ctx) => extract_context_refs(ctx, &self.context_references)?,
                    None => ActorContextRefs::default(),
                };
                ActorEvent::Input {
                    inputs: WireValues::encode(&inputs),
                    context_refs,
                }
            }
            NodeEvent::Timer => ActorEvent::Timer {},
            NodeEvent::UpstreamClosed => ActorEvent::UpstreamClosed {},
        };
        let (request_id, rx) = self
            .guard
            .conn
            .start_request(
                ActorRequestPayload::OnEvent {
                    instance_id: self.guard.instance_id,
                    event: actor_event,
                    now_secs: context.now.as_secs(),
                    now_nanos: context.now.subsec_nanos(),
                    trace: ActorTraceContext::default(),
                },
                MAX_ACTOR_DATA_FRAME,
                Some(&cancel),
            )
            .map_err(map_actor_error)?;
        let reply = self
            .guard
            .conn
            .recv_response(request_id, &rx, Some(&cancel));
        self.guard.conn.finish_request(request_id);
        match reply.map_err(map_actor_error)? {
            ActorResponsePayload::EventReply { effects } => {
                self.buffered_items = effects.buffered_items;
                let emissions = effects
                    .emissions
                    .into_iter()
                    .map(|emission| {
                        Ok(EventEmission {
                            result: emission.result.decode().map_err(map_actor_error)?,
                            batch: emission.batch.map(Into::into),
                        })
                    })
                    .collect::<Result<Vec<_>, NodeExecutionError>>()?;
                Ok(EventEffects {
                    emissions,
                    timer: effects.timer.into(),
                })
            }
            ActorResponsePayload::Error { error } => Err(error.into_execution_error()),
            _ => Err(crate::NodeExecutionFailedSnafu {
                message: "unexpected actor response to OnEvent".to_owned(),
            }
            .build()),
        }
    }

    fn buffered_items(&self) -> Option<usize> {
        self.buffered_items
    }
}

struct ActorStreamProxy {
    guard: InstanceGuard,
    context_references: Vec<ContextReference>,
}

impl StreamNode for ActorStreamProxy {
    fn execute(
        &mut self,
        inputs: Inputs,
        context: &mut ExecutionContext,
        emitter: &mut Emitter<'_>,
    ) -> Result<(), NodeExecutionError> {
        let context_refs = extract_context_refs(context, &self.context_references)?;
        let cancel = context.cancellation();
        let (request_id, rx) = self
            .guard
            .conn
            .start_request(
                ActorRequestPayload::StartStream {
                    instance_id: self.guard.instance_id,
                    inputs: WireValues::encode(&inputs),
                    context_refs,
                    trace: ActorTraceContext::default(),
                },
                MAX_ACTOR_DATA_FRAME,
                Some(&cancel),
            )
            .map_err(map_actor_error)?;
        let outcome = loop {
            let reply = match self
                .guard
                .conn
                .recv_response(request_id, &rx, Some(&cancel))
            {
                Ok(reply) => reply,
                Err(error) => break Err(map_actor_error(error)),
            };
            match reply {
                ActorResponsePayload::Emit { seq, result } => {
                    let decoded = match result.decode() {
                        Ok(decoded) => decoded,
                        Err(error) => {
                            let _ = self.guard.conn.send_one_way(
                                ActorRequestPayload::Cancel {
                                    target_request_id: request_id,
                                },
                                MAX_ACTOR_CONTROL_FRAME,
                            );
                            break Err(map_actor_error(error));
                        }
                    };
                    if let Err(error) = emitter.send(decoded) {
                        let _ = self.guard.conn.send_one_way(
                            ActorRequestPayload::Cancel {
                                target_request_id: request_id,
                            },
                            MAX_ACTOR_CONTROL_FRAME,
                        );
                        break Err(error);
                    }
                    if let Err(error) = self.guard.conn.send_one_way(
                        ActorRequestPayload::EmitAck {
                            target_request_id: request_id,
                            seq,
                        },
                        MAX_ACTOR_CONTROL_FRAME,
                    ) {
                        break Err(map_actor_error(error));
                    }
                }
                ActorResponsePayload::StreamFinished {} => break Ok(()),
                ActorResponsePayload::Error { error } => break Err(error.into_execution_error()),
                _ => {
                    break Err(crate::NodeExecutionFailedSnafu {
                        message: "unexpected actor response to StartStream".to_owned(),
                    }
                    .build());
                }
            }
        };
        self.guard.conn.finish_request(request_id);
        outcome
    }
}

/// Dynamic provider backed by a live `ActorConnection`.
#[derive(Debug)]
pub struct ActorNodeProvider {
    kind: String,
    conn: ActorConnection,
    instantiate: bool,
}

impl ActorNodeProvider {
    pub fn new(kind: impl Into<String>, conn: ActorConnection, instantiate: bool) -> Self {
        Self {
            kind: kind.into(),
            conn,
            instantiate,
        }
    }
}

impl DynamicNodeProvider for ActorNodeProvider {
    fn kind(&self) -> &str {
        &self.kind
    }

    fn instantiate(&self, config: Value) -> Result<PreparedNode, NodeBuildError> {
        let reply = self.conn.prepare(&self.kind, config, self.instantiate)?;
        let metadata = reply.metadata.into_runtime();
        let instance_id = reply.instance_id.unwrap_or(0);
        let guard = InstanceGuard {
            conn: self.conn.clone(),
            instance_id,
        };
        let context_references = metadata.context_references.clone();
        let execution = match reply.executor_kind {
            ActorExecutorKind::Task => NodeExecution::Task(Box::new(ActorTaskProxy {
                guard,
                supports_success_dependencies: reply.supports_success_dependencies,
                context_references,
            })),
            ActorExecutorKind::TaskStream => {
                let outputs = metadata.stream_outputs.clone();
                NodeExecution::TaskStream(Box::new(crate::TaskStreamExecutor::new(
                    Box::new(ActorTaskStreamProxy {
                        guard,
                        supports_success_dependencies: reply.supports_success_dependencies,
                        context_references,
                    }),
                    outputs,
                )))
            }
            ActorExecutorKind::Event => NodeExecution::Event(Box::new(ActorEventProxy {
                guard,
                context_references,
                buffered_items: reply.buffered_items,
            })),
            ActorExecutorKind::Stream => NodeExecution::Stream(Box::new(ActorStreamProxy {
                guard,
                context_references,
            })),
        };
        Ok(PreparedNode::from_parts(execution, metadata))
    }
}

/// A privately spawned local Node Actor process owned by a compiler pass or standalone runner.
pub struct SpawnedActor {
    child: Child,
    socket_dir: PathBuf,
    socket_path: PathBuf,
    conn: ActorConnection,
}

impl SpawnedActor {
    pub fn spawn(package: &str, binary: &Path) -> Result<Self, ActorError> {
        let socket_dir = create_private_socket_dir("mf-actor")?;
        let socket_path = socket_dir.join("actor.sock");
        let mut child = Command::new(binary)
            .arg("--socket")
            .arg(&socket_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|error| {
                StartupSnafu {
                    package: package.to_owned(),
                    reason: format!("could not spawn {binary:?}: {error}"),
                }
                .build()
            })?;

        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let conn = loop {
            match ActorConnection::connect(&socket_path) {
                Ok(conn) => break conn,
                Err(error) => {
                    if let Ok(Some(status)) = child.try_wait() {
                        let _ = fs::remove_dir_all(&socket_dir);
                        return StartupSnafu {
                            package: package.to_owned(),
                            reason: format!("actor process exited early with {status}"),
                        }
                        .fail();
                    }
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = fs::remove_dir_all(&socket_dir);
                        return StartupSnafu {
                            package: package.to_owned(),
                            reason: format!(
                                "timed out waiting for actor socket {socket_path:?}: {error}"
                            ),
                        }
                        .fail();
                    }
                    thread::sleep(CONNECT_RETRY_DELAY);
                }
            }
        };
        Ok(Self {
            child,
            socket_dir,
            socket_path,
            conn,
        })
    }

    pub fn connection(&self) -> ActorConnection {
        self.conn.clone()
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn shutdown(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        let _ = self.conn.shutdown();
        self.conn.close_transport();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.socket_dir);
    }
}

impl Drop for SpawnedActor {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

fn create_private_socket_dir(prefix: &str) -> Result<PathBuf, ActorError> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    for _ in 0..128 {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/{prefix}-{pid}-{seq}"));
        match fs::create_dir(&dir) {
            Ok(()) => {
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                    .context(TransportSnafu)?;
                return Ok(dir);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error).context(TransportSnafu),
        }
    }
    ProtocolSnafu {
        reason: "could not allocate private actor socket directory".to_owned(),
    }
    .fail()
}

/// Resolves an `ActorBinding` binary on disk for standalone execution.
pub fn resolve_actor_binary(
    binding: &ActorBinding,
    runner_executable: Option<&Path>,
) -> Result<PathBuf, ActorError> {
    let filename = format!("mf-actor-{}", binding.package);
    let mut searched = Vec::new();

    if let Some(dir) = std::env::var_os(ACTOR_DIR_ENV) {
        let candidate = PathBuf::from(dir)
            .join(&binding.fingerprint)
            .join(&filename);
        if candidate.is_file() {
            return Ok(candidate);
        }
        searched.push(candidate);
    }

    if let Some(exe) = runner_executable
        && let Some(name) = exe.file_name().and_then(|s| s.to_str())
    {
        let adjacent = exe
            .with_file_name(format!("{name}.actors"))
            .join(&binding.fingerprint)
            .join(&filename);
        if adjacent.is_file() {
            return Ok(adjacent);
        }
        searched.push(adjacent);
    }

    let default_path = PathBuf::from(&binding.default_binary);
    if default_path.is_file() {
        return Ok(default_path);
    }
    searched.push(default_path);

    BinaryNotFoundSnafu {
        package: binding.package.clone(),
        fingerprint: binding.fingerprint.clone(),
        reason: format!("checked {searched:?}"),
    }
    .fail()
}

/// Active Actor connections for one Thin Runner invocation (either hosted via `ActorHub` or locally spawned).
pub struct ActorSession {
    connections: Vec<ActorConnection>,
    spawned: Vec<SpawnedActor>,
}

impl ActorSession {
    /// Connects to hosted `ActorHub` sockets if `MF_ACTOR_HUB_V1` is granted by the immediate parent,
    /// otherwise spawns private local Node Actor processes for the requested bindings.
    pub fn connect_for_runner(
        bindings: &[ActorBinding],
        registry: &mut NodeRegistry,
    ) -> Result<Self, ActorError> {
        if bindings.is_empty() {
            return Ok(Self {
                connections: Vec::new(),
                spawned: Vec::new(),
            });
        }
        let hub_grant = read_hub_grant_from_env()?;
        let runner_exe = std::env::current_exe().ok();
        let mut connections = Vec::with_capacity(bindings.len());
        let mut spawned = Vec::new();

        for binding in bindings {
            let conn = if let Some(grant) = &hub_grant {
                let socket = grant.sockets.get(&binding.fingerprint).ok_or_else(|| {
                    ProtocolSnafu {
                        reason: format!(
                            "ActorHub grant missing socket for `{}` ({})",
                            binding.package, binding.fingerprint
                        ),
                    }
                    .build()
                })?;
                ensure!(
                    socket.is_absolute(),
                    ProtocolSnafu {
                        reason: "ActorHub socket path must be absolute".to_owned(),
                    }
                );
                ActorConnection::connect(socket)?
            } else {
                let binary = resolve_actor_binary(binding, runner_exe.as_deref())?;
                let actor = SpawnedActor::spawn(&binding.package, &binary)?;
                let conn = actor.connection();
                spawned.push(actor);
                conn
            };

            let (remote_version, kinds) = conn.describe()?;
            ensure!(
                remote_version == super::runtime_version(),
                ProtocolSnafu {
                    reason: format!(
                        "actor `{}` runtime version `{remote_version}` differs from runner `{}`",
                        binding.package,
                        super::runtime_version()
                    ),
                }
            );
            for kind in &binding.kinds {
                ensure!(
                    kinds.iter().any(|cap| cap.kind == *kind),
                    ProtocolSnafu {
                        reason: format!(
                            "actor `{}` does not provide expected kind `{kind}`",
                            binding.package
                        ),
                    }
                );
                let provider = Arc::new(ActorNodeProvider::new(kind.clone(), conn.clone(), true));
                registry.register_dynamic(provider).map_err(|error| {
                    ProtocolSnafu {
                        reason: format!("could not register actor kind `{kind}`: {error}"),
                    }
                    .build()
                })?;
            }
            connections.push(conn);
        }

        Ok(Self {
            connections,
            spawned,
        })
    }
}

impl Drop for ActorSession {
    fn drop(&mut self) {
        // Drop connections first so remote hosted actors release owned instances cleanly;
        // then drop spawned local actors which gracefully shut down child processes.
        for conn in &self.connections {
            conn.close_transport();
        }
        self.spawned.clear();
    }
}

fn read_hub_grant_from_env() -> Result<Option<ActorHubGrant>, ActorError> {
    let Some(value) = std::env::var_os(ACTOR_HUB_ENV) else {
        return Ok(None);
    };
    let grant: ActorHubGrant = crate::decode_unique_json(value.as_bytes()).context(CodecSnafu)?;
    if grant.parent != unsafe { libc::getppid() } as u32 {
        return Ok(None);
    }
    Ok(Some(grant))
}
