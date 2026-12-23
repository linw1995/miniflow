//! Out-of-process Node Actor host serving registered providers over a Unix domain socket.

use super::{
    ACTOR_SOCKET_ENV, ActorContextRefs, ActorError, ActorErrorKind, ActorErrorPayload, ActorEvent,
    ActorEventEffects, ActorEventEmission, ActorExecutorKind, ActorRequest, ActorRequestPayload,
    ActorResponse, ActorResponsePayload, ActorTimerUpdate, KindCapability, MAX_ACTOR_CONTROL_FRAME,
    MAX_ACTOR_DATA_FRAME, SerializedNodeMetadata, SerializedNodeResult, runtime_version,
    transport::{configure_socket, read_frame, verify_peer_uid, write_frame},
};
use crate::{
    DiscardSink, EmissionSink, Emitter, EventContext, EventNode, ExecutionContext, NodeEvent,
    NodeExecution, NodeExecutionError, NodeMetadata, NodeRegistry, NodeResult, StreamCancellation,
    StreamError, StreamNode, TaskNode, TaskStreamExecutor, generated::ExecutorKind,
};
use snafu::ResultExt;
use std::{
    collections::{BTreeSet, HashMap},
    fs,
    io::{self, BufReader},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

enum HostedExecutor {
    Task(Arc<dyn TaskNode>),
    TaskStream(Arc<TaskStreamExecutor>),
    Event(Mutex<Box<dyn EventNode>>),
    Stream(Mutex<Box<dyn StreamNode>>),
}

struct HostedInstance {
    kind: String,
    metadata: NodeMetadata,
    executor: HostedExecutor,
}

struct ActiveRequest {
    cancel: StreamCancellation,
    ack_tx: Option<mpsc::Sender<u64>>,
}

struct HostState {
    registry: Arc<NodeRegistry>,
    shutdown: StreamCancellation,
    next_instance_id: AtomicU64,
    instances: Mutex<HashMap<u64, Arc<HostedInstance>>>,
}

impl HostState {
    fn new(registry: Arc<NodeRegistry>, shutdown: StreamCancellation) -> Self {
        Self {
            registry,
            shutdown,
            next_instance_id: AtomicU64::new(1),
            instances: Mutex::new(HashMap::new()),
        }
    }

    fn insert_instance(&self, instance: HostedInstance) -> u64 {
        let id = self.next_instance_id.fetch_add(1, Ordering::Relaxed);
        self.instances
            .lock()
            .unwrap()
            .insert(id, Arc::new(instance));
        id
    }

    fn get_instance(&self, id: u64) -> Option<Arc<HostedInstance>> {
        self.instances.lock().unwrap().get(&id).cloned()
    }

    fn remove_instance(&self, id: u64) {
        self.instances.lock().unwrap().remove(&id);
    }
}

struct ActorEmissionSink {
    request_id: u64,
    writer: Arc<Mutex<UnixStream>>,
    cancel: StreamCancellation,
    ack_rx: mpsc::Receiver<u64>,
    next_seq: u64,
}

impl EmissionSink for ActorEmissionSink {
    fn is_connected(&self) -> bool {
        self.cancel.failure().is_none()
    }

    fn send(&mut self, result: NodeResult) -> Result<(), StreamError> {
        if let Some(error) = self.cancel.failure() {
            return Err(error);
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        let response = ActorResponse {
            request_id: self.request_id,
            payload: ActorResponsePayload::Emit {
                seq,
                result: SerializedNodeResult::encode(&result),
            },
        };
        {
            let mut stream = self.writer.lock().unwrap();
            write_frame(
                &mut stream,
                &response,
                MAX_ACTOR_DATA_FRAME,
                Some(&self.cancel),
            )
            .map_err(|error| {
                crate::StreamExecutionSnafu {
                    message: format!("failed to send actor emission: {error}"),
                }
                .build()
            })?;
        }
        // Rendezvous backpressure: block until client acknowledges delivery or cancels.
        loop {
            if let Some(error) = self.cancel.failure() {
                return Err(error);
            }
            match self.ack_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(acked) if acked == seq => return Ok(()),
                Ok(acked) => {
                    return Err(crate::StreamExecutionSnafu {
                        message: format!("unexpected actor emit ack {acked}, expected {seq}"),
                    }
                    .build());
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(crate::StreamExecutionSnafu {
                        message: "actor client disconnected before acknowledging emission"
                            .to_owned(),
                    }
                    .build());
                }
            }
        }
    }
}

fn send_response(
    writer: &Arc<Mutex<UnixStream>>,
    request_id: u64,
    payload: ActorResponsePayload,
    limit: usize,
) {
    let response = ActorResponse {
        request_id,
        payload,
    };
    let mut stream = writer.lock().unwrap();
    let _ = write_frame(&mut stream, &response, limit, None);
}

fn build_context(
    context_refs: ActorContextRefs,
    cancellation: StreamCancellation,
) -> Result<ExecutionContext, ActorErrorPayload> {
    let values = context_refs
        .values
        .decode()
        .map_err(|error| ActorErrorPayload {
            kind: ActorErrorKind::Protocol,
            message: format!("invalid context references: {error}"),
        })?;
    let mut ctx = ExecutionContext::default();
    ctx.set_cancellation(cancellation);
    ctx.set_actor_references(values, context_refs.skipped);
    Ok(ctx)
}

fn handle_connection(stream: UnixStream, state: Arc<HostState>) {
    if verify_peer_uid(&stream).is_err() {
        return;
    }
    if configure_socket(&stream).is_err() {
        return;
    }
    let Ok(writer_stream) = stream.try_clone() else {
        return;
    };
    let writer = Arc::new(Mutex::new(writer_stream));
    let mut reader = BufReader::new(stream);

    let connection_cancel = state.shutdown.child();
    let owned_instances = Arc::new(Mutex::new(BTreeSet::<u64>::new()));
    let active_requests = Arc::new(Mutex::new(HashMap::<u64, ActiveRequest>::new()));
    let mut workers: Vec<JoinHandle<()>> = Vec::new();

    loop {
        let request = match read_frame::<ActorRequest>(
            &mut reader,
            MAX_ACTOR_DATA_FRAME,
            Some(&connection_cancel),
        ) {
            Ok(Some(request)) => request,
            Ok(None) | Err(_) => break,
        };

        let request_id = request.request_id;
        match request.payload {
            ActorRequestPayload::Health {} => {
                send_response(
                    &writer,
                    request_id,
                    ActorResponsePayload::Ok {},
                    MAX_ACTOR_CONTROL_FRAME,
                );
            }
            ActorRequestPayload::Shutdown {} => {
                send_response(
                    &writer,
                    request_id,
                    ActorResponsePayload::Ok {},
                    MAX_ACTOR_CONTROL_FRAME,
                );
                state.shutdown.cancel(
                    crate::StreamExecutionSnafu {
                        message: "actor host shutdown requested".to_owned(),
                    }
                    .build(),
                );
                break;
            }
            ActorRequestPayload::Describe {} => {
                let mut kinds: Vec<_> = state
                    .registry
                    .iter()
                    .map(|registration| KindCapability {
                        kind: registration.kind.to_owned(),
                        accepts_subgraphs: registration.accepts_subgraphs(),
                        has_flow_bindings: matches!(
                            registration.factory,
                            crate::NodeFactory::WithFlowBindings { .. }
                        ),
                    })
                    .collect();
                kinds.sort_by(|a, b| a.kind.cmp(&b.kind));
                send_response(
                    &writer,
                    request_id,
                    ActorResponsePayload::DescribeReply {
                        runtime_version: runtime_version().to_owned(),
                        kinds,
                    },
                    MAX_ACTOR_CONTROL_FRAME,
                );
            }
            ActorRequestPayload::Prepare {
                kind,
                config,
                instantiate,
            } => {
                let response =
                    match prepare_node(&state, &owned_instances, &kind, config, instantiate) {
                        Ok(payload) => payload,
                        Err(error) => ActorResponsePayload::Error { error },
                    };
                send_response(&writer, request_id, response, MAX_ACTOR_CONTROL_FRAME);
            }
            ActorRequestPayload::CloseInstance { instance_id } => {
                if owned_instances.lock().unwrap().remove(&instance_id) {
                    state.remove_instance(instance_id);
                }
                send_response(
                    &writer,
                    request_id,
                    ActorResponsePayload::Ok {},
                    MAX_ACTOR_CONTROL_FRAME,
                );
            }
            ActorRequestPayload::Cancel { target_request_id } => {
                if let Some(active) = active_requests.lock().unwrap().get(&target_request_id) {
                    active.cancel.cancel(
                        crate::StreamExecutionSnafu {
                            message: "actor request cancelled by client".to_owned(),
                        }
                        .build(),
                    );
                }
            }
            ActorRequestPayload::EmitAck {
                target_request_id,
                seq,
            } => {
                if let Some(active) = active_requests.lock().unwrap().get(&target_request_id)
                    && let Some(tx) = &active.ack_tx
                {
                    let _ = tx.send(seq);
                }
            }
            ActorRequestPayload::InvokeTask {
                instance_id,
                inputs,
                context_refs,
                trace: _,
            } => {
                let cancel = connection_cancel.child();
                active_requests.lock().unwrap().insert(
                    request_id,
                    ActiveRequest {
                        cancel: cancel.clone(),
                        ack_tx: None,
                    },
                );
                let state = Arc::clone(&state);
                let writer = Arc::clone(&writer);
                let active_requests = Arc::clone(&active_requests);
                workers.push(thread::spawn(move || {
                    let payload =
                        run_invoke_task(&state, instance_id, inputs, context_refs, cancel);
                    active_requests.lock().unwrap().remove(&request_id);
                    send_response(&writer, request_id, payload, MAX_ACTOR_DATA_FRAME);
                }));
            }
            ActorRequestPayload::InvokeTaskStream {
                instance_id,
                inputs,
                context_refs,
                emit_connected,
                trace: _,
            } => {
                let cancel = connection_cancel.child();
                let (ack_tx, ack_rx) = mpsc::channel();
                active_requests.lock().unwrap().insert(
                    request_id,
                    ActiveRequest {
                        cancel: cancel.clone(),
                        ack_tx: Some(ack_tx),
                    },
                );
                let state = Arc::clone(&state);
                let writer = Arc::clone(&writer);
                let active_requests = Arc::clone(&active_requests);
                workers.push(thread::spawn(move || {
                    let payload = run_invoke_task_stream(
                        &state,
                        request_id,
                        instance_id,
                        inputs,
                        context_refs,
                        emit_connected,
                        cancel,
                        ack_rx,
                        &writer,
                    );
                    active_requests.lock().unwrap().remove(&request_id);
                    send_response(&writer, request_id, payload, MAX_ACTOR_DATA_FRAME);
                }));
            }
            ActorRequestPayload::OnEvent {
                instance_id,
                event,
                now_secs,
                now_nanos,
                trace: _,
            } => {
                let cancel = connection_cancel.child();
                active_requests.lock().unwrap().insert(
                    request_id,
                    ActiveRequest {
                        cancel: cancel.clone(),
                        ack_tx: None,
                    },
                );
                let state = Arc::clone(&state);
                let writer = Arc::clone(&writer);
                let active_requests = Arc::clone(&active_requests);
                workers.push(thread::spawn(move || {
                    let payload =
                        run_on_event(&state, instance_id, event, now_secs, now_nanos, cancel);
                    active_requests.lock().unwrap().remove(&request_id);
                    send_response(&writer, request_id, payload, MAX_ACTOR_DATA_FRAME);
                }));
            }
            ActorRequestPayload::StartStream {
                instance_id,
                inputs,
                context_refs,
                trace: _,
            } => {
                let cancel = connection_cancel.child();
                let (ack_tx, ack_rx) = mpsc::channel();
                active_requests.lock().unwrap().insert(
                    request_id,
                    ActiveRequest {
                        cancel: cancel.clone(),
                        ack_tx: Some(ack_tx),
                    },
                );
                let state = Arc::clone(&state);
                let writer = Arc::clone(&writer);
                let active_requests = Arc::clone(&active_requests);
                workers.push(thread::spawn(move || {
                    let payload = run_start_stream(
                        &state,
                        request_id,
                        instance_id,
                        inputs,
                        context_refs,
                        cancel,
                        ack_rx,
                        &writer,
                    );
                    active_requests.lock().unwrap().remove(&request_id);
                    send_response(&writer, request_id, payload, MAX_ACTOR_DATA_FRAME);
                }));
            }
        }
        // Reap finished worker handles opportunistically so long-lived connections stay bounded.
        workers.retain(|handle| !handle.is_finished());
    }

    // Client disconnected or host shutting down: cancel all in-flight work and reclaim owned instances.
    connection_cancel.cancel(
        crate::StreamExecutionSnafu {
            message: "actor client connection closed".to_owned(),
        }
        .build(),
    );
    active_requests.lock().unwrap().clear();
    for handle in workers {
        let _ = handle.join();
    }
    for instance_id in owned_instances.lock().unwrap().iter().copied() {
        state.remove_instance(instance_id);
    }
}

fn prepare_node(
    state: &HostState,
    owned_instances: &Mutex<BTreeSet<u64>>,
    kind: &str,
    config: serde_json::Value,
    instantiate: bool,
) -> Result<ActorResponsePayload, ActorErrorPayload> {
    let Some(registration) = state.registry.get(kind) else {
        return Err(ActorErrorPayload {
            kind: ActorErrorKind::BuildFailed,
            message: format!("unknown node kind `{kind}` in actor host"),
        });
    };
    let prepared = registration
        .instantiate(config)
        .map_err(|error| ActorErrorPayload::from_build_error(&error))?;
    let executor_kind = ActorExecutorKind::from(ExecutorKind::of(&prepared.execution));
    let supports_success_dependencies = prepared
        .execution
        .as_task_node()
        .is_some_and(TaskNode::supports_success_dependencies);
    let metadata = SerializedNodeMetadata::from_runtime(&prepared.metadata).map_err(|error| {
        ActorErrorPayload {
            kind: ActorErrorKind::Protocol,
            message: format!("failed to serialize node metadata for `{kind}`: {error}"),
        }
    })?;
    let buffered_items = match &prepared.execution {
        NodeExecution::Event(event) => event.buffered_items(),
        _ => None,
    };

    let instance_id = if instantiate {
        let executor = match prepared.execution {
            NodeExecution::Task(task) => HostedExecutor::Task(Arc::from(task)),
            NodeExecution::TaskStream(task) => HostedExecutor::TaskStream(Arc::new(*task)),
            NodeExecution::Event(event) => HostedExecutor::Event(Mutex::new(event)),
            NodeExecution::Stream(stream) => HostedExecutor::Stream(Mutex::new(stream)),
        };
        let id = state.insert_instance(HostedInstance {
            kind: kind.to_owned(),
            metadata: prepared.metadata,
            executor,
        });
        owned_instances.lock().unwrap().insert(id);
        Some(id)
    } else {
        None
    };

    Ok(ActorResponsePayload::PrepareReply {
        metadata,
        executor_kind,
        supports_success_dependencies,
        instance_id,
        buffered_items,
    })
}

fn run_invoke_task(
    state: &HostState,
    instance_id: u64,
    inputs: crate::callback::WireValues,
    context_refs: ActorContextRefs,
    cancel: StreamCancellation,
) -> ActorResponsePayload {
    let Some(instance) = state.get_instance(instance_id) else {
        return ActorResponsePayload::Error {
            error: ActorErrorPayload {
                kind: ActorErrorKind::Protocol,
                message: format!("unknown actor instance {instance_id}"),
            },
        };
    };
    let inputs = match inputs.decode() {
        Ok(inputs) => inputs,
        Err(error) => {
            return ActorResponsePayload::Error {
                error: ActorErrorPayload {
                    kind: ActorErrorKind::Protocol,
                    message: format!("invalid task inputs: {error}"),
                },
            };
        }
    };
    let mut ctx = match build_context(context_refs, cancel.clone()) {
        Ok(ctx) => ctx,
        Err(error) => return ActorResponsePayload::Error { error },
    };
    let result = match &instance.executor {
        HostedExecutor::Task(task) => task.execute(inputs, &mut ctx),
        HostedExecutor::TaskStream(task) => task.execute(inputs, &mut ctx),
        _ => {
            return ActorResponsePayload::Error {
                error: ActorErrorPayload {
                    kind: ActorErrorKind::Protocol,
                    message: format!("actor instance {instance_id} is not a TaskNode"),
                },
            };
        }
    };
    match result {
        Ok(result) => ActorResponsePayload::TaskResult {
            result: SerializedNodeResult::encode(&result),
        },
        Err(error) => map_exec_error(error, &cancel),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_invoke_task_stream(
    state: &HostState,
    request_id: u64,
    instance_id: u64,
    inputs: crate::callback::WireValues,
    context_refs: ActorContextRefs,
    emit_connected: bool,
    cancel: StreamCancellation,
    ack_rx: mpsc::Receiver<u64>,
    writer: &Arc<Mutex<UnixStream>>,
) -> ActorResponsePayload {
    let Some(instance) = state.get_instance(instance_id) else {
        return ActorResponsePayload::Error {
            error: ActorErrorPayload {
                kind: ActorErrorKind::Protocol,
                message: format!("unknown actor instance {instance_id}"),
            },
        };
    };
    let HostedExecutor::TaskStream(task) = &instance.executor else {
        return ActorResponsePayload::Error {
            error: ActorErrorPayload {
                kind: ActorErrorKind::Protocol,
                message: format!("actor instance {instance_id} is not a TaskStreamNode"),
            },
        };
    };
    let inputs = match inputs.decode() {
        Ok(inputs) => inputs,
        Err(error) => {
            return ActorResponsePayload::Error {
                error: ActorErrorPayload {
                    kind: ActorErrorKind::Protocol,
                    message: format!("invalid task-stream inputs: {error}"),
                },
            };
        }
    };
    let mut ctx = match build_context(context_refs, cancel.clone()) {
        Ok(ctx) => ctx,
        Err(error) => return ActorResponsePayload::Error { error },
    };
    let result = if emit_connected {
        let mut sink = ActorEmissionSink {
            request_id,
            writer: Arc::clone(writer),
            cancel: cancel.clone(),
            ack_rx,
            next_seq: 0,
        };
        task.execute_with_sink(inputs, &mut ctx, &mut sink)
    } else {
        task.execute_with_sink(inputs, &mut ctx, &mut DiscardSink)
    };
    match result {
        Ok(result) => ActorResponsePayload::TaskResult {
            result: SerializedNodeResult::encode(&result),
        },
        Err(error) => map_exec_error(error, &cancel),
    }
}

fn run_on_event(
    state: &HostState,
    instance_id: u64,
    event: ActorEvent,
    now_secs: u64,
    now_nanos: u32,
    cancel: StreamCancellation,
) -> ActorResponsePayload {
    let Some(instance) = state.get_instance(instance_id) else {
        return ActorResponsePayload::Error {
            error: ActorErrorPayload {
                kind: ActorErrorKind::Protocol,
                message: format!("unknown actor instance {instance_id}"),
            },
        };
    };
    let HostedExecutor::Event(node) = &instance.executor else {
        return ActorResponsePayload::Error {
            error: ActorErrorPayload {
                kind: ActorErrorKind::Protocol,
                message: format!("actor instance {instance_id} is not an EventNode"),
            },
        };
    };
    let (node_event, input_ctx) = match event {
        ActorEvent::Input {
            inputs,
            context_refs,
        } => {
            let inputs = match inputs.decode() {
                Ok(inputs) => inputs,
                Err(error) => {
                    return ActorResponsePayload::Error {
                        error: ActorErrorPayload {
                            kind: ActorErrorKind::Protocol,
                            message: format!("invalid event inputs: {error}"),
                        },
                    };
                }
            };
            let ctx = match build_context(context_refs, cancel.clone()) {
                Ok(ctx) => ctx,
                Err(error) => return ActorResponsePayload::Error { error },
            };
            (NodeEvent::Input(inputs), Some(ctx))
        }
        ActorEvent::Timer {} => (NodeEvent::Timer, None),
        ActorEvent::UpstreamClosed {} => (NodeEvent::UpstreamClosed, None),
    };
    let now = Duration::new(now_secs, now_nanos);
    let context = EventContext {
        now,
        input: input_ctx.as_ref(),
    };
    let mut guard = node.lock().unwrap();
    match guard.on_event(node_event, &context) {
        Ok(effects) => {
            let buffered_items = guard.buffered_items();
            let emissions = effects
                .emissions
                .into_iter()
                .map(|emission| ActorEventEmission {
                    result: SerializedNodeResult::encode(&emission.result),
                    batch: emission.batch.map(Into::into),
                })
                .collect();
            ActorResponsePayload::EventReply {
                effects: ActorEventEffects {
                    emissions,
                    timer: ActorTimerUpdate::from(effects.timer),
                    buffered_items,
                },
            }
        }
        Err(error) => map_exec_error(error, &cancel),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_start_stream(
    state: &HostState,
    request_id: u64,
    instance_id: u64,
    inputs: crate::callback::WireValues,
    context_refs: ActorContextRefs,
    cancel: StreamCancellation,
    ack_rx: mpsc::Receiver<u64>,
    writer: &Arc<Mutex<UnixStream>>,
) -> ActorResponsePayload {
    let Some(instance) = state.get_instance(instance_id) else {
        return ActorResponsePayload::Error {
            error: ActorErrorPayload {
                kind: ActorErrorKind::Protocol,
                message: format!("unknown actor instance {instance_id}"),
            },
        };
    };
    let HostedExecutor::Stream(stream_node) = &instance.executor else {
        return ActorResponsePayload::Error {
            error: ActorErrorPayload {
                kind: ActorErrorKind::Protocol,
                message: format!("actor instance {instance_id} is not a StreamNode"),
            },
        };
    };
    let inputs = match inputs.decode() {
        Ok(inputs) => inputs,
        Err(error) => {
            return ActorResponsePayload::Error {
                error: ActorErrorPayload {
                    kind: ActorErrorKind::Protocol,
                    message: format!("invalid stream inputs: {error}"),
                },
            };
        }
    };
    let mut ctx = match build_context(context_refs, cancel.clone()) {
        Ok(ctx) => ctx,
        Err(error) => return ActorResponsePayload::Error { error },
    };
    let mut sink = ActorEmissionSink {
        request_id,
        writer: Arc::clone(writer),
        cancel: cancel.clone(),
        ack_rx,
        next_seq: 0,
    };
    let mut emitter = Emitter::new(
        instance.kind.as_str(),
        &instance.metadata.ports.outputs,
        cancel.clone(),
        &mut sink,
    );
    let mut guard = stream_node.lock().unwrap();
    match guard.execute(inputs, &mut ctx, &mut emitter) {
        Ok(()) => ActorResponsePayload::StreamFinished {},
        Err(error) => map_exec_error(error, &cancel),
    }
}

fn map_exec_error(error: NodeExecutionError, cancel: &StreamCancellation) -> ActorResponsePayload {
    if cancel.failure().is_some() {
        return ActorResponsePayload::Error {
            error: ActorErrorPayload {
                kind: ActorErrorKind::Cancelled,
                message: error.to_string(),
            },
        };
    }
    ActorResponsePayload::Error {
        error: ActorErrorPayload::from_execution_error(&error),
    }
}

/// Serves an already-bound Unix socket listener until `shutdown` is cancelled.
pub fn serve_listener(
    listener: UnixListener,
    registry: Arc<NodeRegistry>,
    shutdown: StreamCancellation,
) -> Result<(), ActorError> {
    listener
        .set_nonblocking(true)
        .context(super::TransportSnafu)?;
    let state = Arc::new(HostState::new(registry, shutdown.clone()));
    let mut connections: Vec<JoinHandle<()>> = Vec::new();
    while shutdown.failure().is_none() {
        match listener.accept() {
            Ok((stream, _)) => {
                let state = Arc::clone(&state);
                connections.push(thread::spawn(move || handle_connection(stream, state)));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                connections.retain(|handle| !handle.is_finished());
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context(super::TransportSnafu),
        }
    }
    for handle in connections {
        let _ = handle.join();
    }
    Ok(())
}

/// Binds a private Unix socket at `socket_path` (mode 0600) and serves registered providers.
pub fn serve_socket_path(
    socket_path: &Path,
    registry: Arc<NodeRegistry>,
    shutdown: StreamCancellation,
) -> Result<(), ActorError> {
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent).context(super::TransportSnafu)?;
    }
    if socket_path.exists() {
        let _ = fs::remove_file(socket_path);
    }
    let listener = UnixListener::bind(socket_path).context(super::TransportSnafu)?;
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))
        .context(super::TransportSnafu)?;
    let result = serve_listener(listener, registry, shutdown);
    let _ = fs::remove_file(socket_path);
    result
}

/// Standard `main()` implementation for generated standalone Node Actor binaries.
pub fn main() -> ExitCode {
    match run_main() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run_main() -> Result<(), Box<dyn std::error::Error>> {
    let socket_path = parse_socket_arg()?;
    let registry = Arc::new(NodeRegistry::from_inventory()?);
    let shutdown = StreamCancellation::default();
    let mut signals = crate::RunnerSignals::new()?;
    signals.bind(shutdown.clone())?;
    serve_socket_path(&socket_path, registry, shutdown)?;
    Ok(())
}

fn parse_socket_arg() -> Result<PathBuf, ActorError> {
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--socket" {
            let path = args.next().ok_or_else(|| {
                super::ProtocolSnafu {
                    reason: "--socket requires a path argument".to_owned(),
                }
                .build()
            })?;
            return Ok(PathBuf::from(path));
        }
        if let Some(value) = arg.to_str().and_then(|s| s.strip_prefix("--socket=")) {
            return Ok(PathBuf::from(value));
        }
    }
    if let Some(path) = std::env::var_os(ACTOR_SOCKET_ENV) {
        return Ok(PathBuf::from(path));
    }
    super::ProtocolSnafu {
        reason: format!(
            "missing --socket <PATH> argument or {ACTOR_SOCKET_ENV} environment variable"
        ),
    }
    .fail()
}
