use crate::{
    Emitter, EventContext, EventEffects, EventEmission, EventNode, ExecutionContext, FlowOutputs,
    Inputs, MessageSchedule, NodeEvent, NodeExecution, NodeExecutionError, NodeResult,
    PreparedStream, StreamExecution, StreamNode, StreamPlan, TimerUpdate, WorkerPool,
};
use mf_telemetry::{
    event::FailurePhase,
    observation::{StreamCallback, StreamObservation},
    stream::{StreamCounts, StreamFailure, StreamMessage, StreamTrigger},
};
use serde::Serialize;
use snafu::{OptionExt, ResultExt, Snafu, ensure};
use std::{
    collections::{BTreeSet, VecDeque},
    error::Error,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Condvar, Mutex, MutexGuard, Weak, mpsc},
    task::{Wake, Waker},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Snafu)]
pub enum StreamError {
    #[snafu(
        display("invalid stream runtime configuration: {message}"),
        visibility(pub)
    )]
    Configuration { message: String },
    #[snafu(display("could not claim stream stdio: {source}"), visibility(pub))]
    Stdio {
        #[snafu(source(from(std::io::Error, Arc::new)))]
        source: Arc<std::io::Error>,
    },
    #[snafu(
        display("could not start stream thread `{thread}`: {source}"),
        visibility(pub)
    )]
    ThreadSpawn {
        thread: String,
        #[snafu(source(from(std::io::Error, Arc::new)))]
        source: Arc<std::io::Error>,
    },
    #[snafu(display("stream worker preparation failed: {source}"))]
    WorkerStartup {
        #[snafu(source(from(crate::WorkerPoolError, Arc::new)))]
        source: Arc<crate::WorkerPoolError>,
    },
    #[snafu(display("invalid stream input: {message}"), visibility(pub))]
    InputFailure { message: String },
    #[snafu(
        display("invalid stream input at line {line}: {source}"),
        visibility(pub)
    )]
    InputRecord {
        line: u64,
        #[snafu(source(from(Box<dyn std::error::Error + Send + Sync>, Arc::from)))]
        source: Arc<dyn std::error::Error + Send + Sync>,
    },
    #[snafu(display("invalid stream input: {source}"), visibility(pub))]
    InputValidation {
        #[snafu(source(from(crate::WorkflowRunError, Arc::new)))]
        source: Arc<crate::WorkflowRunError>,
    },
    #[snafu(display("stream output failed: {message}"))]
    Output { message: String },
    #[snafu(display("stream output failed: {source}"), visibility(pub))]
    OutputWrite {
        #[snafu(source(from(std::io::Error, Arc::new)))]
        source: Arc<std::io::Error>,
    },
    #[snafu(display("stream output RPC failed: {source}"), visibility(pub))]
    OutputRpc {
        #[snafu(source(from(crate::callback::CallbackError, Arc::new)))]
        source: Arc<crate::callback::CallbackError>,
    },
    #[snafu(display("stream output failed: {source}"), visibility(pub))]
    OutputEncode {
        #[snafu(source(from(serde_json::Error, Arc::new)))]
        source: Arc<serde_json::Error>,
    },
    #[snafu(display("stream execution failed: {message}"), visibility(pub))]
    Execution { message: String },
    #[snafu(display(
        "stream execution failed in domain {} message {}: {source}",
        message.domain, message.sequence
    ))]
    Workflow {
        message: MessageId,
        #[snafu(source(from(crate::WorkflowRunError, Arc::new)))]
        source: Arc<crate::WorkflowRunError>,
    },
    #[snafu(display("stream event node `{definition_id}` failed: {source}"))]
    Event {
        definition_id: crate::DefinitionId,
        #[snafu(source(from(crate::NodeExecutionError, Arc::new)))]
        source: Arc<crate::NodeExecutionError>,
    },
    #[snafu(
        display("stream producer node `{definition_id}` failed: {source}"),
        visibility(pub)
    )]
    Producer {
        definition_id: crate::DefinitionId,
        #[snafu(source(from(NodeExecutionError, Arc::new)))]
        source: Arc<NodeExecutionError>,
    },
    #[snafu(display("stream resource limit: {message}"), visibility(pub))]
    Resource { message: String },
}

impl StreamError {
    pub fn phase(&self) -> &'static str {
        match self {
            Self::Configuration { .. }
            | Self::ThreadSpawn { .. }
            | Self::WorkerStartup { .. }
            | Self::Stdio { .. } => "preparation",
            Self::InputFailure { .. } | Self::InputRecord { .. } | Self::InputValidation { .. } => {
                "input"
            }
            Self::Output { .. }
            | Self::OutputWrite { .. }
            | Self::OutputRpc { .. }
            | Self::OutputEncode { .. } => "output",
            Self::Resource { .. } => "resource",
            Self::Producer { source, .. } | Self::Event { source, .. } => {
                execution_error_phase(source.as_ref())
            }
            Self::Workflow { source, .. } => execution_error_phase(source.as_ref()),
            Self::Execution { .. } => "execution",
        }
    }
}

fn execution_error_phase(mut cause: &(dyn Error + 'static)) -> &'static str {
    loop {
        match cause.downcast_ref::<NodeExecutionError>() {
            Some(NodeExecutionError::OutputEncode { .. }) => return "output",
            Some(NodeExecutionError::PluginFailed { source }) => {
                cause = source.as_ref();
                continue;
            }
            _ => {}
        }
        if cause
            .downcast_ref::<crate::WorkflowRunError>()
            .is_some_and(crate::WorkflowRunError::is_output_error)
        {
            return "output";
        }
        if let Some(error) = cause.downcast_ref::<StreamError>() {
            return error.phase();
        }
        let Some(source) = cause.source() else {
            return "execution";
        };
        cause = source;
    }
}

pub trait StreamClock: Send + Sync {
    fn now(&self) -> Duration;
    /// Custom clocks wake every registered instance after advancing logical time.
    fn register_waker(&self, _waker: Waker) {}
}

pub struct MonotonicClock(Instant);
impl Default for MonotonicClock {
    fn default() -> Self {
        Self(Instant::now())
    }
}
impl StreamClock for MonotonicClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
}

pub struct StreamOptions {
    pub clock: Arc<dyn StreamClock>,
    pub observation: Option<StreamObservation>,
    pub snapshots: Option<crate::SnapshotRecorder>,
    pub arguments: crate::WorkflowArguments,
    pub portals: crate::NodeValues,
    pub cancellation: crate::StreamCancellation,
    pub stdin: Option<crate::TextInput>,
}
impl Default for StreamOptions {
    fn default() -> Self {
        Self {
            clock: Arc::new(MonotonicClock::default()),
            observation: None,
            snapshots: None,
            arguments: crate::WorkflowArguments::default(),
            portals: Default::default(),
            cancellation: Default::default(),
            stdin: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct MessageId {
    pub domain: usize,
    pub sequence: u64,
}

#[derive(Clone, Debug)]
pub struct StreamOutput {
    pub message: MessageId,
    pub outputs: FlowOutputs,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamSummary {
    pub startup_frames: u64,
    pub emitted_messages: u64,
    pub completed_frames: u64,
    pub delivered_outputs: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamMetrics {
    pub pending_frames: usize,
    pub active_workers: usize,
}

struct Frame {
    message: MessageId,
    context: ExecutionContext,
    states: Vec<ExecutionDomainState>,
    remaining: usize,
    pending_deps: Vec<usize>,
    ready: BTreeSet<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExecutionDomainState {
    Pending,
    Running,
    Complete,
}

impl Frame {
    fn new(message: MessageId, context: ExecutionContext, schedule: &MessageSchedule) -> Self {
        let ready = schedule
            .initial_deps
            .iter()
            .enumerate()
            .filter_map(|(rank, &pending)| (pending == 0).then_some(rank))
            .collect();
        Self {
            message,
            context,
            states: vec![ExecutionDomainState::Pending; schedule.domains.len()],
            remaining: schedule.domains.len(),
            pending_deps: schedule.initial_deps.to_vec(),
            ready,
        }
    }

    fn complete(&self) -> bool {
        self.remaining == 0
    }

    fn domain_completed(&mut self, schedule: &MessageSchedule, execution_domain: usize) {
        let rank = schedule.local[execution_domain];
        self.states[rank] = ExecutionDomainState::Complete;
        self.remaining -= 1;
        for &successor in schedule.successors[rank].iter() {
            let pending = &mut self.pending_deps[successor];
            *pending -= 1;
            if *pending == 0 {
                self.ready.insert(successor);
            }
        }
    }
}

#[derive(Default)]
struct Domain {
    frame: Option<Frame>,
    occupied: bool,
    closed: bool,
}

struct QueuedEmission {
    message: MessageId,
    emission: EventEmission,
}

struct Operator {
    emission: crate::StreamEmissionBinding,
    executor: OperatorExecutor,
    deadline: Option<Duration>,
    pending: VecDeque<QueuedEmission>,
    closed: bool,
}

enum OperatorExecutor {
    Event(Box<dyn EventNode>),
    Producer(Producer),
}

struct Producer {
    node: Option<ProducerNode>,
    worker: Option<WorkerPool<ProducerJob>>,
    active: bool,
}

enum ProducerNode {
    Stream(Box<dyn StreamNode>),
    TaskStream(Box<crate::TaskStreamExecutor>),
}

enum InvocationCallback {
    Stream(StreamCallback),
    Inherited {
        context: Box<ExecutionContext>,
        step: crate::context::StepObservation,
    },
}

impl InvocationCallback {
    fn enter(&self) -> opentelemetry::ContextGuard {
        match self {
            Self::Stream(callback) => callback.enter(),
            Self::Inherited { step, .. } => step.enter(),
        }
    }

    fn set_input_selections(&mut self, selected: Vec<mf_telemetry::event::InputSelection>) {
        match self {
            Self::Stream(callback) => callback.set_input_selections(selected),
            Self::Inherited { step, .. } => step.set_input_selections(selected),
        }
    }

    fn started(&mut self) {
        match self {
            Self::Stream(callback) => callback.started(),
            Self::Inherited { context, step } => step.started(context),
        }
    }

    fn succeeded(self, count: usize, ports: Vec<String>) {
        self.succeeded_with_loop_summary(count, ports, None);
    }

    fn succeeded_with_loop_summary(
        self,
        count: usize,
        ports: Vec<String>,
        summary: Option<mf_telemetry::event::LoopSummary>,
    ) {
        match self {
            Self::Stream(callback) => callback.succeeded_with_loop_summary(count, ports, summary),
            Self::Inherited { mut context, step } => {
                step.succeeded(&mut context, ports, Vec::new(), summary)
            }
        }
    }

    fn failed(self, phase: FailurePhase, message: String) {
        match self {
            Self::Stream(callback) => callback.failed(phase, message),
            Self::Inherited { mut context, step } => step.failed(&mut context, phase, message),
        }
    }

    fn buffered(&self, items: usize) {
        if let Self::Stream(callback) = self {
            callback.buffered(items);
        }
    }

    fn flushed(&self, message: StreamMessage, count: usize, reason: &'static str) {
        if let Self::Stream(callback) = self {
            callback.flushed(message, count, reason);
        }
    }
}

struct ProducerJob {
    message: MessageId,
    execution_domain: usize,
    context: ExecutionContext,
    detached: bool,
    inputs: Inputs,
    callback: Option<InvocationCallback>,
}

struct DomainJob {
    message: MessageId,
    execution_domain: usize,
    context: ExecutionContext,
}

struct Completion {
    message: MessageId,
    execution_domain: usize,
    context: ExecutionContext,
    result: Result<(), StreamError>,
    failure_node: Option<String>,
    producer: bool,
    detached: bool,
}

struct State {
    output: Option<StreamOutput>,
    delivered: Option<usize>,
    delivery_pending: bool,
    completions: VecDeque<Completion>,
    domains: Vec<Domain>,
    operators: Vec<Option<Operator>>,
    sequences: Vec<u64>,
    active_workers: usize,
    worker_queue_full: bool,
    failure: Option<StreamError>,
    failure_node: Option<String>,
    done: bool,
    summary: StreamSummary,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    execution: StreamExecution,
    observation: Option<StreamObservation>,
    snapshots: Option<crate::SnapshotRecorder>,
    cancellation: crate::StreamCancellation,
    invocation: Mutex<ExecutionContext>,
    workers: crate::RuntimeWorkerHandle,
    max_parallel_domains: usize,
}

impl Shared {
    fn fail(&self, error: StreamError) {
        let mut state = self.state.lock().unwrap();
        if !state.done && state.failure.is_none() {
            state.failure = Some(error);
        }
        let failure = state.failure.clone();
        drop(state);
        if let Some(failure) = failure {
            self.cancellation.cancel(failure);
        }
        self.changed.notify_all();
    }
}

/// A borrowed, non-cloneable output sink for one producer invocation.
struct ProducerEmitter<'a> {
    shared: &'a Shared,
    plan: &'a StreamPlan,
    index: usize,
    binding: crate::StreamEmissionBinding,
    emitted: usize,
    ports: BTreeSet<String>,
    publication_failed: bool,
}

fn capture_snapshot(
    shared: &Shared,
    node: &str,
    inputs: &Inputs,
    outputs: &crate::Outputs,
    outcome: crate::SnapshotOutcome,
) {
    if let Some(recorder) = &shared.snapshots {
        recorder.record(crate::SnapshotEvent {
            scope: shared.invocation.lock().unwrap().invocation_path(),
            node: node.into(),
            snapshot: crate::NodeSnapshot {
                inputs: crate::snapshot::ports_snapshot(inputs),
                outputs: crate::snapshot::ports_snapshot(outputs),
                skipped: Arc::from([]),
                outcome,
                error: None,
            },
        });
    }
}

impl crate::EmissionSink for ProducerEmitter<'_> {
    fn is_connected(&self) -> bool {
        self.binding.connected
    }

    /// Wait for queue capacity and transfer one validated result to the runtime.
    /// Failure wakes waiting senders. Success does not imply downstream completion.
    fn send(&mut self, result: NodeResult) -> Result<(), StreamError> {
        self.admit(result)
    }
}

impl ProducerEmitter<'_> {
    fn admit(&mut self, result: NodeResult) -> Result<(), StreamError> {
        let mut state = self.shared.state.lock().unwrap();
        loop {
            if let Some(error) = &state.failure {
                return Err(error.clone());
            }
            if state.operators[self.index].as_ref().unwrap().pending.len()
                < self.plan.execution().limits.max_pending_messages
            {
                break;
            }
            state = self.shared.changed.wait(state).unwrap();
        }
        let ports = result.outputs.keys().cloned().collect::<Vec<_>>();
        let admitted: Result<(), StreamError> = (|| {
            let emitted = self.emitted.checked_add(1).context(ResourceSnafu {
                message: "producer emission counter exhausted",
            })?;
            enqueue_emission(
                &mut state,
                self.plan,
                self.index,
                &self.binding,
                result.into(),
            )?;
            self.emitted = emitted;
            self.ports.extend(ports);
            Ok(())
        })();
        if let Err(error) = &admitted {
            self.publication_failed = true;
            state.failure = Some(error.clone());
            state.failure_node = Some(self.plan.nodes()[self.index].definition_id.to_string());
        }
        self.shared.changed.notify_all();
        drop(state);
        admitted
    }
}

impl Producer {
    fn submit(
        &mut self,
        job: ProducerJob,
        shared: &Arc<Shared>,
        plan: &Arc<StreamPlan>,
    ) -> Result<(), StreamError> {
        if self.worker.is_none() {
            let node = Mutex::new(self.node.take().expect("producer has not started"));
            let shared = Arc::clone(shared);
            let plan = Arc::clone(plan);
            self.worker = Some(
                WorkerPool::new(1, move |job| {
                    run_producer(&mut node.lock().unwrap(), job, &shared, &plan);
                })
                .context(WorkerStartupSnafu)?,
            );
        }
        if self.worker.as_ref().unwrap().try_submit(job).is_err() {
            return ExecutionSnafu {
                message: "producer worker unavailable",
            }
            .fail();
        }
        self.active = true;
        Ok(())
    }
}

fn run_producer(
    node: &mut ProducerNode,
    mut job: ProducerJob,
    shared: &Arc<Shared>,
    plan: &Arc<StreamPlan>,
) {
    let index = plan.execution_domain(job.execution_domain).nodes[0].index();
    let _span = job.callback.as_ref().map(InvocationCallback::enter);
    let mut sink = ProducerEmitter {
        shared,
        plan,
        index,
        binding: plan.emission_binding(index).clone(),
        emitted: 0,
        ports: BTreeSet::new(),
        publication_failed: false,
    };
    let failure = shared.state.lock().unwrap().failure.clone();
    let mut loop_summary = None;
    let result = if let Some(error) = failure {
        Err(error)
    } else {
        if let Some(callback) = job.callback.as_mut() {
            callback.started();
        }
        catch_unwind(AssertUnwindSafe(|| match node {
            ProducerNode::Stream(node) => {
                capture_snapshot(
                    shared,
                    plan.nodes()[index].definition_id.as_str(),
                    &job.inputs,
                    &crate::Outputs::new(),
                    crate::SnapshotOutcome::Started,
                );
                job.context
                    .with_node(plan.nodes()[index].definition_id.clone(), |context| {
                        let mut emitter = Emitter::with_sink_validation(
                            plan.nodes()[index].definition_id.clone(),
                            &plan.emission_node(index).metadata.ports.outputs,
                            context.cancellation(),
                            &mut sink,
                        );
                        emitter.set_snapshot_context(context);
                        let result = node.execute(job.inputs, context, &mut emitter);
                        if let Some(error) = context.cancellation().failure() {
                            return Err(error.into());
                        }
                        result
                    })
            }
            ProducerNode::TaskStream(node) => job
                .context
                .execute_task_stream(&plan.nodes()[index], node, job.inputs, &mut sink)
                .map(|summary| loop_summary = summary),
        }))
        .unwrap_or_else(|payload| Err(panic_error(payload).into()))
        .context(ProducerSnafu {
            definition_id: plan.nodes()[index].definition_id.clone(),
        })
        .and_then(|()| {
            shared
                .state
                .lock()
                .unwrap()
                .failure
                .clone()
                .map_or(Ok(()), Err)
        })
    };
    if result.is_ok() && matches!(node, ProducerNode::TaskStream(_)) {
        for port in &plan.nodes()[index].metadata.ports.outputs {
            if matches!(
                job.context.output(&crate::output_id(
                    plan.nodes()[index].definition_id.as_str(),
                    &port.name
                )),
                Ok(crate::ContextValue::Value(_))
            ) {
                sink.ports.insert(port.name.to_string());
            }
        }
    }
    if let Some(callback) = job.callback {
        match &result {
            Ok(()) => callback.succeeded_with_loop_summary(
                sink.emitted,
                sink.ports.into_iter().collect(),
                loop_summary,
            ),
            Err(error) => callback.failed(
                if sink.publication_failed || error.phase() == "output" {
                    FailurePhase::Publication
                } else {
                    FailurePhase::Execution
                },
                error.to_string(),
            ),
        }
    }
    if result.is_err() {
        job.context = ExecutionContext::default();
    }
    let failure_node = result
        .is_err()
        .then(|| plan.nodes()[index].definition_id.to_string());
    shared
        .state
        .lock()
        .unwrap()
        .completions
        .push_back(Completion {
            message: job.message,
            execution_domain: job.execution_domain,
            context: job.context,
            result,
            failure_node,
            producer: true,
            detached: job.detached,
        });
    shared.changed.notify_all();
}

fn workflow_error_node(error: &crate::WorkflowRunError) -> String {
    match error {
        crate::WorkflowRunError::Dependency { definition_id, .. }
        | crate::WorkflowRunError::SuccessDependency { definition_id, .. }
        | crate::WorkflowRunError::InputType { definition_id, .. }
        | crate::WorkflowRunError::OutputType { definition_id, .. }
        | crate::WorkflowRunError::InvalidOutput { definition_id, .. }
        | crate::WorkflowRunError::OutputSelection { definition_id, .. }
        | crate::WorkflowRunError::Context { definition_id, .. }
        | crate::WorkflowRunError::NodeExecution { definition_id, .. } => definition_id.to_string(),
        crate::WorkflowRunError::WorkflowInputs { .. }
        | crate::WorkflowRunError::NodeTarget { .. }
        | crate::WorkflowRunError::HostCallback { .. }
        | crate::WorkflowRunError::WorkerPool { .. } => "<workflow>".to_owned(),
    }
}

struct ClockWake(Weak<Shared>);
impl Wake for ClockWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        if let Some(shared) = self.0.upgrade() {
            let _guard = shared.state.lock().unwrap();
            shared.changed.notify_all();
        }
    }
}

struct FailureWake(Weak<Shared>);
impl Wake for FailureWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        if let Some(shared) = self.0.upgrade()
            && let Some(failure) = shared.cancellation.failure()
        {
            shared.fail(failure);
        }
    }
}

pub struct StreamDelivery {
    output: Option<StreamOutput>,
    shared: Arc<Shared>,
}

impl StreamDelivery {
    pub fn output(&self) -> &StreamOutput {
        self.output.as_ref().expect("delivery is pending")
    }
    pub fn acknowledge(mut self) -> Result<StreamOutput, StreamError> {
        let output = self.output.take().expect("delivery is acknowledged once");
        let mut state = self.shared.state.lock().unwrap();
        if let Some(error) = &state.failure {
            return Err(error.clone());
        }
        state.delivered = Some(output.message.domain);
        state.delivery_pending = false;
        take_sequence(&mut state.summary.delivered_outputs).inspect_err(|error| {
            state.failure = Some(error.clone());
            self.shared.changed.notify_all();
        })?;
        self.shared.changed.notify_all();
        Ok(output)
    }
    pub fn fail(mut self, error: StreamError) {
        self.output.take();
        self.shared.fail(error);
    }
}

impl Drop for StreamDelivery {
    fn drop(&mut self) {
        if self.output.is_some() {
            self.shared.fail(
                OutputSnafu {
                    message: "delivery was dropped before acknowledgement",
                }
                .build(),
            );
        }
    }
}

pub struct StreamInstance {
    shared: Arc<Shared>,
    coordinator: Option<JoinHandle<()>>,
}

impl PreparedStream {
    pub fn start(self) -> Result<StreamInstance, StreamError> {
        self.start_with_options(StreamOptions::default())
    }

    pub fn start_with_options(self, options: StreamOptions) -> Result<StreamInstance, StreamError> {
        self.start_with_runtime_options(options, crate::RuntimeOptions::default())
    }

    pub fn start_with_runtime_options(
        self,
        mut options: StreamOptions,
        runtime_options: crate::RuntimeOptions,
    ) -> Result<StreamInstance, StreamError> {
        let observation = options.observation.clone();
        let mut context = ExecutionContext::default();
        context.set_portals(std::mem::take(&mut options.portals));
        context.set_cancellation(options.cancellation.clone());
        context.configure_worker_limit(runtime_options.max_parallel_domains);
        let result = self.start_inner(options, runtime_options, context);
        if let (Err(error), Some(observation)) = (&result, observation) {
            observation.finish(
                StreamCounts::default(),
                Some(StreamFailure {
                    phase: error.phase().into(),
                    message: error.to_string(),
                    node: None,
                }),
            );
        }
        result
    }

    /// Starts a nested stream with the caller-owned invocation environment.
    /// Scope, snapshots and future resources are retained. Cancellation
    /// uses an invocation-local child token: the caller can cancel this stream, but
    /// ordinary stream failures and explicit child cancellation do not cancel callers.
    pub fn start_in_context(
        self,
        mut context: ExecutionContext,
    ) -> Result<StreamInstance, StreamError> {
        context.set_cancellation(context.cancellation().child());
        let options = StreamOptions {
            arguments: context.workflow_arguments().clone(),
            snapshots: context.snapshot_recorder().cloned(),
            ..StreamOptions::default()
        };
        let runtime_options = crate::RuntimeOptions {
            max_parallel_domains: context.worker_limit(),
        };
        self.start_inner(options, runtime_options, context)
    }

    fn start_inner(
        self,
        options: StreamOptions,
        runtime_options: crate::RuntimeOptions,
        mut context: ExecutionContext,
    ) -> Result<StreamInstance, StreamError> {
        let (prepared, operator_states) = self.into_parts();
        let domain_limit = prepared
            .execution()
            .limits
            .workers
            .min(runtime_options.max_parallel_domains.get());
        let worker_limit = std::num::NonZeroUsize::new(domain_limit)
            .expect("validated stream worker limit is positive");
        if let Some(capture) = &options.snapshots {
            context.set_snapshot_recorder(capture.clone());
        }
        if let Some(input) = options.stdin {
            context.set_stdin(input);
        }
        let cancellation = context.cancellation();
        context.set_workflow_arguments(options.arguments);
        context.configure_worker_limit(worker_limit);
        context
            .bind_workflow_inputs(prepared.input_schema())
            .context(InputValidationSnafu)?;
        if let Some(observation) = &options.observation {
            context.set_frame_observation(observation.startup_frame());
        }
        let inherited_workers = context.existing_worker_scope();
        let execution_workers = context.worker_scope();
        if context.worker_handle().is_none()
            && let Some(workers) = inherited_workers
            && prepared.nodes().iter().any(|node| node.node.is_some())
        {
            context.set_worker_handle(workers.initialize().context(WorkerStartupSnafu)?);
        }
        let owned_workers = if context.worker_handle().is_none() {
            Some(start_workers(&prepared, runtime_options)?)
        } else {
            None
        };
        let workers = context.worker_handle().unwrap_or_else(|| {
            owned_workers
                .as_ref()
                .expect("stream owns its workers")
                .handle()
        });
        context.set_worker_handle(workers.clone());
        let invocation = context.fork_domain_with_observation(context.observation().cloned());
        let domain_count = prepared.message_sources().len();
        let mut domains: Vec<_> = (0..domain_count).map(|_| Domain::default()).collect();
        domains[0].frame = Some(Frame::new(
            MessageId {
                domain: 0,
                sequence: 0,
            },
            context,
            prepared.message_schedule(0),
        ));
        domains[0].occupied = true;
        let operators = operator_states
            .into_iter()
            .enumerate()
            .map(|(index, state)| {
                state.map(|state| Operator {
                    emission: prepared.emission_binding(index).clone(),
                    executor: match state {
                        NodeExecution::Event(state) => OperatorExecutor::Event(state),
                        NodeExecution::Stream(node) => OperatorExecutor::Producer(Producer {
                            node: Some(ProducerNode::Stream(node)),
                            worker: None,
                            active: false,
                        }),
                        NodeExecution::TaskStream(node) => OperatorExecutor::Producer(Producer {
                            node: Some(ProducerNode::TaskStream(node)),
                            worker: None,
                            active: false,
                        }),
                        NodeExecution::Task(_) => {
                            unreachable!("tasks remain in the plan")
                        }
                    },
                    deadline: None,
                    pending: VecDeque::new(),
                    closed: false,
                })
            })
            .collect();
        let plan = prepared;
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                output: None,
                delivered: None,
                delivery_pending: false,
                completions: VecDeque::new(),
                domains,
                operators,
                sequences: vec![0; domain_count],
                active_workers: 0,
                worker_queue_full: false,
                failure: None,
                failure_node: None,
                done: false,
                summary: StreamSummary {
                    startup_frames: 1,
                    ..Default::default()
                },
            }),
            changed: Condvar::new(),
            execution: plan.execution().clone(),
            observation: options.observation,
            snapshots: options.snapshots,
            cancellation,
            invocation: Mutex::new(invocation),
            workers: workers.clone(),
            max_parallel_domains: worker_limit.get(),
        });
        shared
            .cancellation
            .register(Waker::from(Arc::new(FailureWake(Arc::downgrade(&shared)))));
        options
            .clock
            .register_waker(Waker::from(Arc::new(ClockWake(Arc::downgrade(&shared)))));
        let coordinator_shared = Arc::clone(&shared);
        let parent_context = opentelemetry::Context::current();
        let coordinator = thread::Builder::new()
            .name("workflow-stream".into())
            .spawn(move || {
                let _parent_guard = parent_context.attach();
                let result = catch_unwind(AssertUnwindSafe(|| {
                    coordinate(&coordinator_shared, &plan, options.clock.as_ref(), &workers)
                }));
                if let Err(payload) = result {
                    let mut state = coordinator_shared
                        .state
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner());
                    coordinator_shared.state.clear_poison();
                    let failure = state
                        .failure
                        .get_or_insert_with(|| panic_error(payload))
                        .clone();
                    drop(state);
                    coordinator_shared.cancellation.cancel(failure);
                    coordinator_shared.changed.notify_all();
                }
                wait_for_domain_workers(&coordinator_shared);
                drop(owned_workers);
                drop(execution_workers);
                finish_instance(&coordinator_shared);
            })
            .context(ThreadSpawnSnafu {
                thread: "workflow-stream",
            })?;
        Ok(StreamInstance {
            shared,
            coordinator: Some(coordinator),
        })
    }
}

impl StreamInstance {
    pub fn is_finished(&self) -> bool {
        self.shared.state.lock().unwrap().done
    }

    pub fn cancellation(&self) -> crate::StreamCancellation {
        self.shared.cancellation.clone()
    }
    pub fn fail(&self, error: StreamError) {
        self.shared.fail(error);
    }
    pub fn recv(&self) -> Result<Option<StreamOutput>, StreamError> {
        self.receive()?.map(StreamDelivery::acknowledge).transpose()
    }

    pub fn receive(&self) -> Result<Option<StreamDelivery>, StreamError> {
        let mut state = self.shared.state.lock().unwrap();
        loop {
            if let Some(error) = &state.failure {
                return Err(error.clone());
            }
            // The acknowledgement slot belongs to the coordinator until it releases the domain.
            if !state.delivery_pending
                && state.delivered.is_none()
                && let Some(output) = state.output.take()
            {
                state.delivery_pending = true;
                drop(state);
                return Ok(Some(StreamDelivery {
                    output: Some(output),
                    shared: Arc::clone(&self.shared),
                }));
            }
            if state.done {
                return Ok(None);
            }
            state = self.wait_for_progress(state);
        }
    }

    fn wait_for_progress<'a>(&'a self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        if self.shared.workers.is_current_worker() {
            // A receiver may itself occupy the only inherited worker. Release
            // scheduler state before helping jobs submitted by the coordinator.
            drop(state);
            let helped = self.shared.workers.help_one();
            let state = self.shared.state.lock().unwrap();
            if helped {
                return state;
            }
            self.shared
                .changed
                .wait_timeout(state, Duration::from_millis(1))
                .unwrap()
                .0
        } else {
            self.shared.changed.wait(state).unwrap()
        }
    }

    fn wait_until_done(&self) {
        let mut state = self.shared.state.lock().unwrap();
        while !state.done {
            state = self.wait_for_progress(state);
        }
    }

    pub fn summary(&self) -> StreamSummary {
        self.shared.state.lock().unwrap().summary.clone()
    }

    pub fn execution(&self) -> &StreamExecution {
        &self.shared.execution
    }

    pub fn failure(&self) -> Option<StreamError> {
        self.shared.state.lock().unwrap().failure.clone()
    }

    pub fn metrics(&self) -> StreamMetrics {
        let state = self.shared.state.lock().unwrap();
        if state.done {
            return StreamMetrics::default();
        }
        StreamMetrics {
            pending_frames: state
                .domains
                .iter()
                .filter(|domain| domain.occupied)
                .count(),
            active_workers: state.active_workers,
        }
    }

    pub fn join(mut self) -> Result<StreamSummary, StreamError> {
        self.wait_until_done();
        if let Some(coordinator) = self.coordinator.take() {
            coordinator.join().map_err(panic_error)?;
        }
        let state = self.shared.state.lock().unwrap();
        match &state.failure {
            Some(error) => Err(error.clone()),
            None => Ok(state.summary.clone()),
        }
    }
}

impl Drop for StreamInstance {
    fn drop(&mut self) {
        if let Some(coordinator) = self.coordinator.take() {
            self.shared.fail(
                ExecutionSnafu {
                    message: "stream instance dropped before completion",
                }
                .build(),
            );
            self.wait_until_done();
            let _ = coordinator.join();
        }
    }
}

fn wait_for_domain_workers(shared: &Shared) {
    let mut state = shared.state.lock().unwrap();
    loop {
        while let Some(completion) = state.completions.pop_front() {
            if !completion.producer {
                state.active_workers -= 1;
            }
        }
        if state.active_workers == 0 {
            return;
        }
        state = shared.changed.wait(state).unwrap();
    }
}

fn start_workers(
    plan: &StreamPlan,
    runtime_options: crate::RuntimeOptions,
) -> Result<WorkerPool<crate::worker::WorkerJob>, StreamError> {
    let active_domains = plan
        .execution_domains()
        .domains()
        .iter()
        .filter(|domain| {
            domain
                .nodes
                .iter()
                .any(|node_id| plan.nodes()[node_id.index()].node.is_some())
        })
        .count();
    let count = plan
        .execution()
        .limits
        .workers
        .min(runtime_options.max_parallel_domains.get())
        .min(active_domains);
    WorkerPool::new(count, crate::worker::WorkerJob::run).context(WorkerStartupSnafu)
}

fn run_domain_job(mut job: DomainJob, shared: Arc<Shared>, plan: Arc<StreamPlan>) {
    let _context = shared
        .observation
        .as_ref()
        .and_then(|_| job.context.observation().map(crate::RunObservation::enter));
    let domain = plan.execution_domain(job.execution_domain);
    let first_node = domain
        .nodes
        .first()
        .map(|node_id| plan.nodes()[node_id.index()].definition_id.to_string());
    let execution_result: (Result<(), StreamError>, Option<String>) =
        if let Some(error) = shared.state.lock().unwrap().failure.clone() {
            (Err(error), first_node.clone())
        } else {
            match catch_unwind(AssertUnwindSafe(|| {
                plan.execute_domain(job.execution_domain, &mut job.context)
            })) {
                Ok(result) => {
                    let failure_node = result.as_ref().err().map(workflow_error_node);
                    let result = result.context(WorkflowSnafu {
                        message: job.message,
                    });
                    (result, failure_node)
                }
                Err(payload) => (Err(panic_error(payload)), first_node.clone()),
            }
        };
    let (result, failure_node) = execution_result;
    if result.is_err() {
        job.context = ExecutionContext::default();
    }
    shared
        .state
        .lock()
        .unwrap()
        .completions
        .push_back(Completion {
            message: job.message,
            execution_domain: job.execution_domain,
            context: job.context,
            result,
            failure_node,
            producer: false,
            detached: false,
        });
    shared.changed.notify_all();
}

fn coordinate(
    shared: &Arc<Shared>,
    plan: &Arc<StreamPlan>,
    clock: &dyn StreamClock,
    workers: &crate::RuntimeWorkerHandle,
) {
    let mut guard = shared.state.lock().unwrap();
    loop {
        while let Some(completion) = guard.completions.pop_front() {
            if !completion.producer {
                guard.active_workers -= 1;
            }
            let message_domain = completion.message.domain;
            let node = plan.execution_domain(completion.execution_domain).nodes[0].index();
            if completion.producer {
                let operator = guard.operators[node].as_mut().unwrap();
                if let OperatorExecutor::Producer(producer) = &mut operator.executor {
                    producer.active = false;
                }
                if completion.message.domain == 0 {
                    operator.closed = true;
                }
            }
            if let Err(error) = completion.result {
                if guard.failure.is_none() {
                    guard.failure_node = completion
                        .failure_node
                        .or_else(|| Some(plan.nodes()[node].definition_id.to_string()));
                }
                guard.failure.get_or_insert(error);
            }
            if guard.failure.is_none()
                && !completion.detached
                && let Some(frame) = guard.domains[message_domain].frame.as_mut()
            {
                frame.context.merge_domain_outputs(
                    &completion.context,
                    plan.execution_domain(completion.execution_domain)
                        .nodes
                        .iter()
                        .map(|node_id| &plan.nodes()[node_id.index()]),
                );
                frame.domain_completed(
                    plan.message_schedule(message_domain),
                    completion.execution_domain,
                );
            }
        }
        if let Err(failure) = check_failure(&mut guard, shared) {
            drop(guard);
            shared.cancellation.cancel(failure);
            shared.changed.notify_all();
            break;
        }
        if let Some(domain) = guard.delivered.take() {
            release_domain(&mut guard, domain);
        }
        match tick(guard, plan, workers, clock, shared) {
            Ok((next_guard, progress)) => {
                guard = next_guard;
                shared.changed.notify_all();
                if guard.domains.iter().all(|domain| domain.closed) && guard.output.is_none() {
                    break;
                }
                if progress {
                    drop(guard);
                    thread::yield_now();
                    guard = shared.state.lock().unwrap();
                    continue;
                }
            }
            Err(error) => {
                guard = shared.state.lock().unwrap();
                guard.failure.get_or_insert(error);
                shared.changed.notify_all();
                continue;
            }
        }
        let wait = plan
            .message_sources()
            .skip(1)
            .filter_map(|domain| guard.operators[domain.expect("emission domain")].as_ref())
            .filter(|operator| {
                operator.pending.len() < plan.execution().limits.max_pending_messages
            })
            .filter_map(|operator| {
                operator
                    .deadline
                    .map(|deadline| deadline.saturating_sub(clock.now()))
            })
            .chain(guard.worker_queue_full.then_some(Duration::from_millis(10)))
            .min();
        // A shared pool can be full of unrelated jobs. Its capacity notifications
        // do not use this invocation's condition variable, and this invocation may
        // have no accepted jobs that could wake it. Retry only while a submission
        // was rejected; ordinary idle/timer waits retain their normal behavior.
        guard = match wait {
            Some(wait) => shared.changed.wait_timeout(guard, wait).unwrap().0,
            None => shared.changed.wait(guard).unwrap(),
        };
    }
}

fn tick<'a>(
    mut guard: MutexGuard<'a, State>,
    plan: &Arc<StreamPlan>,
    workers: &crate::RuntimeWorkerHandle,
    clock: &dyn StreamClock,
    shared: &'a Arc<Shared>,
) -> Result<(MutexGuard<'a, State>, bool), StreamError> {
    let mut progress = false;
    guard.worker_queue_full = false;
    for source in plan.message_sources().skip(1) {
        let index = source.expect("emission domain");
        let due = guard.operators[index]
            .as_ref()
            .filter(|operator| {
                !operator.closed
                    && operator.pending.len() < plan.execution().limits.max_pending_messages
            })
            .and_then(|operator| {
                operator
                    .deadline
                    .filter(|deadline| *deadline <= clock.now())
            });
        if due.is_some() {
            guard.operators[index].as_mut().unwrap().deadline = None;
            let callback;
            (guard, callback) =
                event_callback(guard, shared, plan, index, None, StreamTrigger::Timer)?;
            guard = invoke_event(
                guard,
                shared,
                plan,
                index,
                NodeEvent::Timer,
                EventContext {
                    now: clock.now(),
                    input: None,
                },
                callback,
            )?;
            progress = true;
        }
    }
    for domain in 1..guard.domains.len() {
        if guard.domains[domain].occupied {
            continue;
        }
        let source = plan.program().messages[domain]
            .source
            .expect("emission domain");
        let Some(queued) = guard.operators[source]
            .as_mut()
            .unwrap()
            .pending
            .pop_front()
        else {
            continue;
        };
        let mut context = (guard.operators[source]
            .as_ref()
            .unwrap()
            .emission
            .initialize)(plan, queued.emission.result)
        .context(WorkflowSnafu {
            message: queued.message,
        })?;
        context.inherit_invocation(&shared.invocation.lock().unwrap());
        if let Some(observation) = &shared.observation {
            context.set_frame_observation(observation.frame(stream_message(queued.message)));
        }
        guard.domains[domain].frame = Some(Frame::new(
            queued.message,
            context,
            plan.message_schedule(domain),
        ));
        guard.domains[domain].occupied = true;
        progress = true;
    }
    for message_domain in 0..guard.domains.len() {
        let Some(mut frame) = guard.domains[message_domain].frame.take() else {
            continue;
        };
        if frame.complete() {
            if plan.selects_outputs(message_domain) && guard.output.is_some() {
                guard.domains[message_domain].frame = Some(frame);
                continue;
            }
            take_sequence(&mut guard.summary.completed_frames)?;
            if plan.selects_outputs(message_domain) {
                let outputs = plan
                    .select_outputs(message_domain, &mut frame.context)
                    .context(WorkflowSnafu {
                        message: frame.message,
                    })?;
                guard.output = Some(StreamOutput {
                    message: frame.message,
                    outputs,
                });
            } else {
                release_domain(&mut guard, message_domain);
            }
            progress = true;
            continue;
        }

        let schedule = plan.message_schedule(message_domain);
        let mut deferred = Vec::new();
        let mut cursor = None;
        loop {
            let next = match cursor {
                None => frame.ready.first().copied(),
                Some(last) => frame
                    .ready
                    .range((std::ops::Bound::Excluded(last), std::ops::Bound::Unbounded))
                    .next()
                    .copied(),
            };
            let Some(rank) = next else {
                break;
            };
            frame.ready.remove(&rank);
            cursor = Some(rank);
            let execution_domain = schedule.domains[rank];
            let execution = plan.execution_domain(execution_domain);
            let index = execution.nodes[0].index();
            if let Some(operator) = guard.operators[index].as_ref() {
                if !operator.pending.is_empty() {
                    deferred.push(rank);
                    continue;
                }
                let is_producer = matches!(&operator.executor, OperatorExecutor::Producer(_));
                let returns_terminal = operator.emission.terminal;
                let _ = operator;
                let message = (message_domain != 0).then_some(frame.message);
                let trigger = if message_domain == 0 {
                    StreamTrigger::Startup
                } else {
                    StreamTrigger::Input
                };
                let (inputs, resolution) = match plan
                    .resolve_event_inputs(index, &mut frame.context)
                {
                    Ok(inputs) => inputs,
                    Err(error) => {
                        let callback;
                        (guard, callback) =
                            event_callback(guard, shared, plan, index, message, trigger)?;
                        let _context = callback.as_ref().map(InvocationCallback::enter);
                        guard.failure_node = Some(plan.nodes()[index].definition_id.to_string());
                        drop(guard);
                        if let Some(callback) = callback {
                            callback.failed(FailurePhase::Dependency, error.to_string());
                        }
                        guard = shared.state.lock().unwrap();
                        check_failure(&mut guard, shared)?;
                        return Err(error).context(WorkflowSnafu {
                            message: frame.message,
                        });
                    }
                };
                if resolution.causes.is_empty() {
                    let mut callback;
                    (guard, callback) =
                        event_callback(guard, shared, plan, index, message, trigger)?;
                    let _context = callback.as_ref().map(InvocationCallback::enter);
                    if let Some(callback) = callback.as_mut() {
                        callback.set_input_selections(resolution.selected);
                    }
                    if is_producer {
                        let observation = shared.observation.as_ref().map(|observation| {
                            if message_domain == 0 {
                                observation.startup_frame()
                            } else {
                                observation.frame(stream_message(frame.message))
                            }
                        });
                        let observation =
                            observation.or_else(|| frame.context.observation().cloned());
                        let context = frame.context.fork_domain_with_observation(observation);
                        let detached = message_domain == 0 && !returns_terminal;
                        let operator = guard.operators[index].as_mut().unwrap();
                        let OperatorExecutor::Producer(producer) = &mut operator.executor else {
                            unreachable!("producer kind was checked above")
                        };
                        producer.submit(
                            ProducerJob {
                                message: frame.message,
                                execution_domain,
                                context,
                                inputs,
                                callback,
                                detached,
                            },
                            shared,
                            plan,
                        )?;
                        if detached {
                            frame.domain_completed(schedule, execution_domain);
                        } else {
                            frame.states[rank] = ExecutionDomainState::Running;
                        }
                        progress = true;
                        continue;
                    }
                    guard = invoke_event(
                        guard,
                        shared,
                        plan,
                        index,
                        NodeEvent::Input(inputs),
                        EventContext {
                            now: clock.now(),
                            input: Some(&frame.context),
                        },
                        callback,
                    )?;
                } else {
                    guard = record_event_skipped(
                        guard,
                        shared,
                        plan,
                        index,
                        message,
                        trigger,
                        resolution.selected,
                        resolution.causes.into_iter().collect(),
                    )?;
                }
                if is_producer && message_domain == 0 {
                    guard.operators[index].as_mut().unwrap().closed = true;
                }
                frame.domain_completed(schedule, execution_domain);
                progress = true;
            } else if guard.active_workers < workers.worker_count().min(shared.max_parallel_domains)
            {
                let observation = shared.observation.as_ref().map(|observation| {
                    if frame.message.domain == 0 {
                        observation.startup_frame()
                    } else {
                        observation.frame(stream_message(frame.message))
                    }
                });
                let observation = observation.or_else(|| frame.context.observation().cloned());
                let context = frame
                    .context
                    .fork_domain_snapshot(observation, execution.snapshot_visibility.clone());
                let job_shared = Arc::clone(shared);
                let job_plan = Arc::clone(plan);
                let job = DomainJob {
                    message: frame.message,
                    execution_domain,
                    context,
                };
                let parent_context = opentelemetry::Context::current();
                match workers.try_submit(crate::worker::WorkerJob::new(move || {
                    let _guard = parent_context.attach();
                    run_domain_job(job, job_shared, job_plan)
                })) {
                    Ok(()) => {
                        frame.states[rank] = ExecutionDomainState::Running;
                        guard.active_workers += 1;
                        progress = true;
                    }
                    Err(mpsc::TrySendError::Full(_)) => {
                        guard.worker_queue_full = true;
                        deferred.push(rank);
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => {
                        return ExecutionSnafu {
                            message: "domain worker queue unavailable",
                        }
                        .fail();
                    }
                }
            } else {
                deferred.push(rank);
            }
        }
        for entry in deferred {
            frame.ready.insert(entry);
        }

        if frame.complete() {
            if plan.selects_outputs(message_domain) && guard.output.is_some() {
                guard.domains[message_domain].frame = Some(frame);
                continue;
            }
            take_sequence(&mut guard.summary.completed_frames)?;
            if plan.selects_outputs(message_domain) {
                let outputs = plan
                    .select_outputs(message_domain, &mut frame.context)
                    .context(WorkflowSnafu {
                        message: frame.message,
                    })?;
                guard.output = Some(StreamOutput {
                    message: frame.message,
                    outputs,
                });
            } else {
                release_domain(&mut guard, message_domain);
            }
        } else {
            guard.domains[message_domain].frame = Some(frame);
        }
    }
    if !guard.domains[0].occupied && !guard.domains[0].closed {
        guard.domains[0].closed = true;
        progress = true;
    }
    for domain in 0..guard.domains.len() {
        if guard.domains[domain].closed {
            for &index in plan
                .execution_domains_for_message(domain)
                .iter()
                .flat_map(|&id| plan.execution_domain(id).positions.iter())
            {
                if guard.operators[index]
                    .as_ref()
                    .is_some_and(|operator| !operator.closed && !matches!(&operator.executor, OperatorExecutor::Producer(producer) if producer.active))
                {
                    if matches!(
                        guard.operators[index].as_ref().unwrap().executor,
                        OperatorExecutor::Event(_)
                    ) {
                        let callback;
                        (guard, callback) = event_callback(
                            guard,
                            shared,
                            plan,
                            index,
                            None,
                            StreamTrigger::UpstreamClosed,
                        )?;
                        guard = invoke_event(
                            guard,
                            shared,
                            plan,
                            index,
                            NodeEvent::UpstreamClosed,
                            EventContext {
                                now: clock.now(),
                                input: None,
                            },
                            callback,
                        )?;
                    }
                    let operator = guard.operators[index].as_mut().unwrap();
                    operator.closed = true;
                    operator.deadline = None;
                    progress = true;
                }
            }
        } else if domain > 0 && !guard.domains[domain].occupied {
            let operator = guard.operators[plan.program().messages[domain]
                .source
                .expect("emission domain")]
            .as_ref()
            .unwrap();
            if operator.closed && operator.pending.is_empty() {
                guard.domains[domain].closed = true;
                progress = true;
            }
        }
    }
    Ok((guard, progress))
}

fn event_callback<'a>(
    guard: MutexGuard<'a, State>,
    shared: &'a Shared,
    plan: &StreamPlan,
    index: usize,
    message: Option<MessageId>,
    trigger: StreamTrigger,
) -> Result<(MutexGuard<'a, State>, Option<InvocationCallback>), StreamError> {
    // Span creation synchronously invokes processors that may reenter cancellation.
    drop(guard);
    let id = plan.nodes()[index].definition_id.as_str();
    let callback = if let Some(observation) = &shared.observation {
        observation
            .callback(id, message.map(stream_message), trigger)
            .map(InvocationCallback::Stream)
    } else {
        let mut context = {
            let invocation = shared.invocation.lock().unwrap();
            invocation.fork_domain_with_observation(invocation.observation().cloned())
        };
        context
            .begin_step_observation(id)
            .map(|step| InvocationCallback::Inherited {
                context: Box::new(context),
                step,
            })
    };
    let mut guard = shared.state.lock().unwrap();
    if let Err(error) = check_failure(&mut guard, shared) {
        drop(guard);
        if let Some(callback) = callback {
            callback.failed(FailurePhase::Dependency, error.to_string());
        }
        return Err(error);
    }
    Ok((guard, callback))
}

#[allow(clippy::too_many_arguments)]
fn record_event_skipped<'a>(
    guard: MutexGuard<'a, State>,
    shared: &'a Shared,
    plan: &StreamPlan,
    index: usize,
    message: Option<MessageId>,
    trigger: StreamTrigger,
    selected: Vec<mf_telemetry::event::InputSelection>,
    causes: Vec<mf_telemetry::event::SkipCause>,
) -> Result<MutexGuard<'a, State>, StreamError> {
    // Log processors synchronously invoked during skip reporting may reenter cancellation.
    drop(guard);
    let id = plan.nodes()[index].definition_id.as_str();
    if let Some(observation) = &shared.observation {
        observation.record_node_skipped(id, message.map(stream_message), trigger, selected, causes);
    } else {
        let mut context = {
            let invocation = shared.invocation.lock().unwrap();
            invocation.fork_domain_with_observation(invocation.observation().cloned())
        };
        context.record_step_skipped(id, selected, causes, Vec::new());
    }
    let mut guard = shared.state.lock().unwrap();
    check_failure(&mut guard, shared)?;
    Ok(guard)
}

fn check_failure(state: &mut State, shared: &Shared) -> Result<(), StreamError> {
    // Cancellation may be recorded before its waker acquires the scheduler lock.
    if let Some(error) = state
        .failure
        .clone()
        .or_else(|| shared.cancellation.failure())
    {
        state.failure.get_or_insert(error.clone());
        return Err(error);
    }
    Ok(())
}

fn invoke_event<'a>(
    mut guard: MutexGuard<'a, State>,
    shared: &'a Shared,
    plan: &StreamPlan,
    index: usize,
    event: NodeEvent,
    context: EventContext<'_>,
    mut callback: Option<InvocationCallback>,
) -> Result<MutexGuard<'a, State>, StreamError> {
    let _span = callback.as_ref().map(InvocationCallback::enter);
    // Only the coordinator accesses event operators; workers retain their own producer slots.
    let mut operator = guard.operators[index].take().unwrap();
    drop(guard);
    if let NodeEvent::Input(inputs) = &event {
        capture_snapshot(
            shared,
            plan.nodes()[index].definition_id.as_str(),
            inputs,
            &crate::Outputs::new(),
            crate::SnapshotOutcome::Started,
        );
    }
    if let Some(callback) = callback.as_mut() {
        callback.started();
    }
    let execution = catch_unwind(AssertUnwindSafe(|| {
        let OperatorExecutor::Event(node) = &mut operator.executor else {
            unreachable!("only event nodes receive callbacks");
        };
        let effects = node.on_event(event, &context)?;
        let buffered = callback.as_ref().and_then(|_| node.buffered_items());
        let ports: BTreeSet<_> = effects
            .emissions
            .iter()
            .flat_map(|emission| emission.result.outputs.keys().cloned())
            .collect();
        Ok((effects, buffered, ports.into_iter().collect()))
    }))
    .map_err(panic_error)
    .and_then(|result| {
        result.with_context(|_| EventSnafu {
            definition_id: plan.nodes()[index].definition_id.clone(),
        })
    });
    let mut guard = shared.state.lock().unwrap();
    guard.operators[index] = Some(operator);
    if let Err(error) = check_failure(&mut guard, shared) {
        drop(guard);
        drop(execution);
        if let Some(callback) = callback {
            callback.failed(FailurePhase::Execution, error.to_string());
        }
        return Err(error);
    }

    let mut phase = FailurePhase::Execution;
    let old_pending = guard.operators[index].as_ref().unwrap().pending.len();
    let mut captured = shared.snapshots.as_ref().map(|_| Vec::new());
    let result = (|| -> Result<_, StreamError> {
        let (effects, buffered, ports) = execution?;
        phase = FailurePhase::Publication;
        let count = effects.emissions.len();
        apply_effects(
            &mut guard,
            plan,
            index,
            effects,
            context.now,
            captured.as_mut(),
        )?;
        let flushed: Vec<_> = guard.operators[index]
            .as_ref()
            .unwrap()
            .pending
            .iter()
            .skip(old_pending)
            .filter_map(|emitted| {
                let batch = emitted.emission.batch?;
                let reason = match batch.reason {
                    crate::FlushReason::SizeExceed => "size_exceed",
                    crate::FlushReason::TimeoutExceed => "timeout_exceed",
                    crate::FlushReason::UpstreamClosed => "upstream_closed",
                };
                Some((stream_message(emitted.message), batch.item_count, reason))
            })
            .collect();
        Ok((count, ports, buffered, flushed))
    })();
    if let Some(capture) = captured.filter(|capture| !capture.is_empty()) {
        if let Err(error) = &result {
            guard.failure_node = Some(plan.nodes()[index].definition_id.to_string());
            guard.failure.get_or_insert(error.clone());
        }
        drop(guard);
        for ports in capture {
            capture_snapshot(
                shared,
                plan.nodes()[index].definition_id.as_str(),
                &Inputs::new(),
                &ports,
                crate::SnapshotOutcome::Emitted,
            );
        }
        guard = shared.state.lock().unwrap();
    }
    match result {
        Ok((count, ports, buffered, flushed)) => {
            if let Some(callback) = callback {
                drop(guard);
                if let Some(items) = buffered {
                    callback.buffered(items);
                }
                for (message, count, reason) in flushed {
                    callback.flushed(message, count, reason);
                }
                callback.succeeded(count, ports);
                guard = shared.state.lock().unwrap();
            }
            check_failure(&mut guard, shared)?;
            Ok(guard)
        }
        Err(error) => {
            guard.failure_node = Some(plan.nodes()[index].definition_id.to_string());
            guard.failure.get_or_insert(error.clone());
            drop(guard);
            if let Some(callback) = callback {
                callback.failed(phase, error.to_string());
            }
            Err(error)
        }
    }
}

fn enqueue_emission(
    state: &mut State,
    plan: &StreamPlan,
    index: usize,
    route: &crate::StreamEmissionBinding,
    emission: EventEmission,
) -> Result<MessageId, StreamError> {
    let domain = route.message;
    crate::ExecutionOutputs::validate_result(plan.emission_node(index), &emission.result).context(
        WorkflowSnafu {
            message: MessageId {
                domain,
                sequence: state.sequences[domain],
            },
        },
    )?;
    let sequence = take_sequence(&mut state.sequences[domain])?;
    take_sequence(&mut state.summary.emitted_messages)?;
    if !route.connected {
        return Ok(MessageId { domain, sequence });
    }
    state.operators[index]
        .as_mut()
        .unwrap()
        .pending
        .push_back(QueuedEmission {
            message: MessageId { domain, sequence },
            emission,
        });
    Ok(MessageId { domain, sequence })
}

fn apply_effects(
    state: &mut State,
    plan: &StreamPlan,
    index: usize,
    effects: EventEffects,
    now: Duration,
    mut capture: Option<&mut Vec<crate::Outputs>>,
) -> Result<(), StreamError> {
    let operator = state.operators[index].as_mut().unwrap();
    let binding = operator.emission.clone();
    ensure!(
        !binding.connected
            || effects
                .emissions
                .len()
                .saturating_add(operator.pending.len())
                <= plan.execution().limits.max_pending_messages,
        ResourceSnafu {
            message: format!(
                "node `{}` emitted too many pending messages",
                plan.nodes()[index].definition_id
            ),
        }
    );
    for emission in effects.emissions {
        let ports = capture.as_ref().map(|_| emission.result.outputs.clone());
        enqueue_emission(state, plan, index, &binding, emission)?;
        if let (Some(capture), Some(ports)) = (capture.as_mut(), ports) {
            capture.push(ports);
        }
    }
    let operator = state.operators[index].as_mut().unwrap();
    match effects.timer {
        TimerUpdate::Keep => {}
        TimerUpdate::Cancel => operator.deadline = None,
        TimerUpdate::Set(deadline) => {
            ensure!(
                deadline > now,
                ExecutionSnafu {
                    message: format!(
                        "node `{}` must request a future timer deadline",
                        plan.nodes()[index].definition_id
                    ),
                }
            );
            ensure!(
                Instant::now()
                    .checked_add(deadline.saturating_sub(now))
                    .is_some(),
                ResourceSnafu {
                    message: format!(
                        "node `{}` deadline exceeds the monotonic clock",
                        plan.nodes()[index].definition_id
                    ),
                }
            );
            operator.deadline = Some(deadline);
        }
    }
    Ok(())
}

fn stream_message(message: MessageId) -> StreamMessage {
    StreamMessage {
        domain: message.domain,
        sequence: message.sequence,
    }
}

fn finish_observation(
    shared: &Shared,
    summary: StreamSummary,
    error: Option<StreamError>,
    node: Option<String>,
) {
    if let Some(observation) = &shared.observation {
        let failure = error.map(|error| StreamFailure {
            phase: error.phase().into(),
            message: error.to_string(),
            node,
        });
        observation.finish(
            StreamCounts {
                startup_frames: summary.startup_frames,
                emitted_messages: summary.emitted_messages,
                completed_frames: summary.completed_frames,
                delivered_outputs: summary.delivered_outputs,
            },
            failure,
        );
    }
}

fn release_domain(state: &mut State, domain: usize) {
    state.domains[domain].occupied = false;
}

fn finish_instance(shared: &Shared) {
    let operators = {
        let mut state = shared.state.lock().unwrap();
        std::mem::take(&mut state.operators)
    };
    // Joining workers can run plugin destructors that call back into the instance.
    drop(operators);
    let mut state = shared.state.lock().unwrap();
    state.output = None;
    state.delivered = None;
    state.delivery_pending = false;
    state.completions.clear();
    for domain in &mut state.domains {
        *domain = Domain::default();
        domain.closed = true;
    }
    state.active_workers = 0;
    state.done = true;
    let summary = state.summary.clone();
    let failure = state.failure.clone();
    let node = state.failure_node.clone();
    drop(state);
    // Release the invocation's lazy future backend on this blocking thread, after
    // producer workers, frame contexts, and their destructors have completed.
    *shared.invocation.lock().unwrap() = ExecutionContext::default();
    finish_observation(shared, summary, failure, node);
    shared.changed.notify_all();
}

fn take_sequence(sequence: &mut u64) -> Result<u64, StreamError> {
    let current = *sequence;
    *sequence = current.checked_add(1).context(ResourceSnafu {
        message: "sequence counter exhausted",
    })?;
    Ok(current)
}

pub fn panic_error(payload: Box<dyn std::any::Any + Send>) -> StreamError {
    let message = payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| {
            payload
                .downcast_ref::<&str>()
                .map(|value| (*value).to_owned())
        })
        .unwrap_or_else(|| "node panicked".into());
    ExecutionSnafu { message }.build()
}

#[cfg(test)]
mod tests {

    fn program(
        sources: std::borrow::Cow<'static, [Option<usize>]>,
        node_count: usize,
        selected: std::borrow::Cow<'static, [usize]>,
        execution_domains: crate::ExecutionDomains,
        by_message: std::borrow::Cow<'static, [std::borrow::Cow<'static, [usize]>]>,
        dependencies: std::borrow::Cow<
            'static,
            [std::borrow::Cow<'static, [crate::FlowDependency]>],
        >,
    ) -> crate::StreamProgram {
        let messages = sources
            .iter()
            .enumerate()
            .map(|(message, &source)| {
                let domains = &by_message[message];
                let mut local = vec![usize::MAX; execution_domains.len()];
                for (rank, &domain) in domains.iter().enumerate() {
                    local[domain] = rank;
                }
                let schedule = crate::MessageSchedule {
                    domains: domains.to_vec().into_boxed_slice(),
                    initial_deps: domains
                        .iter()
                        .map(|&domain| {
                            execution_domains.domains()[domain]
                                .predecessors
                                .iter()
                                .filter(|&&previous| local[previous] != usize::MAX)
                                .count()
                        })
                        .collect(),
                    successors: domains
                        .iter()
                        .map(|&domain| {
                            execution_domains.domains()[domain]
                                .successors
                                .iter()
                                .filter_map(|&next| {
                                    (local[next] != usize::MAX).then_some(local[next])
                                })
                                .collect()
                        })
                        .collect(),
                    local: local.into_boxed_slice(),
                };
                crate::StreamMessageProgram {
                    source,
                    schedule,
                    select_outputs: selected.contains(&message).then(|| {
                        Arc::new(move |context: &mut crate::ExecutionContext| {
                            let mut values = crate::FlowOutputs::new();
                            if let Some(value) =
                                context.select_output("sum", "join", "sum", false)?
                            {
                                values.insert("sum".into(), value);
                            }
                            Ok(values)
                        }) as Arc<crate::StreamOutputSelector>
                    }),
                }
            })
            .collect();
        let emissions = (0..node_count)
            .map(|index| {
                sources
                    .iter()
                    .position(|source| *source == Some(index))
                    .map(|message| crate::StreamEmissionBinding {
                        message,
                        connected: selected.contains(&message) || !by_message[message].is_empty(),
                        terminal: false,
                        initialize: Arc::new(move |plan, result| {
                            crate::ExecutionContext::for_message(plan.emission_node(index), result)
                        }),
                    })
            })
            .collect();
        let inputs = dependencies
            .into_owned()
            .into_iter()
            .enumerate()
            .map(|(index, dependencies)| {
                Arc::new(
                    move |plan: &crate::StreamPlan,
                          context: &crate::ExecutionContext,
                          inputs: &mut crate::Inputs,
                          causes| {
                        context.resolve_node_inputs(
                            &plan.nodes()[index],
                            dependencies.iter().map(crate::FlowDependency::borrowed),
                            &[],
                            inputs,
                            causes,
                        )
                    },
                ) as Arc<crate::StreamInputResolver>
            })
            .collect();
        crate::StreamProgram {
            execution_domains,
            messages,
            emissions,
            inputs,
        }
    }
    use super::*;
    #[test]
    fn a_full_inherited_pool_retries_after_unrelated_work_releases_capacity() {
        struct Task;
        impl crate::TaskNode for Task {
            fn execute(
                &self,
                _: Inputs,
                _: &mut ExecutionContext,
            ) -> Result<NodeResult, NodeExecutionError> {
                Ok(NodeResult::default())
            }
        }
        let pool = WorkerPool::new(1, crate::WorkerJob::run).unwrap();
        let (started, running) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        assert!(
            pool.try_submit(crate::WorkerJob::new(move || {
                started.send(()).unwrap();
                let _ = blocked.recv();
            }))
            .is_ok()
        );
        running.recv_timeout(Duration::from_secs(5)).unwrap();
        // One unrelated job occupies the worker; another fills its only queue slot.
        assert!(pool.try_submit(crate::WorkerJob::new(|| {})).is_ok());
        let mut context = ExecutionContext::default();
        context.set_worker_handle(pool.handle());
        let instance = PreparedStream::from_plan(
            StreamExecution::default(),
            vec![crate::FlowNode::new(
                "task",
                crate::PreparedNode::from_parts(
                    NodeExecution::Task(Box::new(Task)),
                    crate::NodeMetadata::default(),
                ),
            )],
            program(
                vec![None].into(),
                1,
                vec![].into(),
                crate::ExecutionDomains::from_parts(
                    vec![crate::ExecutionDomain {
                        id: 0,
                        nodes: vec![crate::NodeId::new(0)].into(),
                        positions: vec![0].into(),
                        predecessors: vec![].into(),
                        successors: vec![].into(),
                        first_position: 0,
                        snapshot_visibility: crate::OutputVisibility::Borrowed(&[]),
                    }]
                    .into(),
                    vec![std::borrow::Cow::Owned(vec![])].into(),
                ),
                vec![std::borrow::Cow::Owned(vec![0])].into(),
                vec![std::borrow::Cow::Owned(vec![])].into(),
            ),
            Default::default(),
        )
        .start_in_context(context)
        .unwrap();
        let mut state = instance.shared.state.lock().unwrap();
        while !state.worker_queue_full {
            let wait = instance
                .shared
                .changed
                .wait_timeout(state, Duration::from_secs(5))
                .unwrap();
            state = wait.0;
            assert!(
                !wait.1.timed_out(),
                "coordinator never attempted the saturated pool"
            );
        }
        assert_eq!(state.active_workers, 0);
        drop(state);
        release.send(()).unwrap();
        // No accepted job or timer belongs to this instance, so only its bounded
        // Full retry can make progress after the unrelated queue drains.
        let mut state = instance.shared.state.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !state.done {
            let wait = instance
                .shared
                .changed
                .wait_timeout(state, deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            state = wait.0;
            assert!(
                !wait.1.timed_out() || state.done,
                "stream stalled after shared queue capacity was released"
            );
        }
        drop(state);
        assert_eq!(instance.join().unwrap().completed_frames, 1);
    }

    #[test]
    fn identities_fail_before_wraparound() {
        let mut sequence = u64::MAX;
        assert!(take_sequence(&mut sequence).is_err());
        assert_eq!(sequence, u64::MAX);
    }

    #[test]
    fn nonfuture_timer_requests_fail_without_spinning() {
        struct Start;
        impl crate::TaskNode for Start {
            fn execute(
                &self,
                _: Inputs,
                _: &mut ExecutionContext,
            ) -> Result<NodeResult, NodeExecutionError> {
                Ok(crate::Outputs::from([("item".into(), serde_json::json!(1).into())]).into())
            }
        }
        struct Timer;

        impl EventNode for Timer {
            fn on_event(
                &mut self,
                event: NodeEvent,
                context: &EventContext<'_>,
            ) -> Result<EventEffects, crate::NodeExecutionError> {
                Ok(EventEffects {
                    emissions: Vec::new(),
                    timer: if matches!(event, NodeEvent::UpstreamClosed) {
                        TimerUpdate::Cancel
                    } else {
                        TimerUpdate::Set(context.now)
                    },
                })
            }
        }
        let plan = PreparedStream::from_plan(
            StreamExecution {
                limits: Default::default(),
            },
            vec![
                crate::FlowNode::new(
                    "start",
                    crate::PreparedNode::from_parts(
                        crate::NodeExecution::Task(Box::new(Start)),
                        crate::NodePorts {
                            inputs: Vec::new(),
                            outputs: vec![crate::PortSpec::new(
                                "item",
                                crate::ValueType::Int64,
                                true,
                            )],
                        },
                    ),
                ),
                crate::FlowNode::new(
                    "timer",
                    crate::PreparedNode::from_parts(
                        crate::NodeExecution::Event(Box::new(Timer)),
                        crate::NodeMetadata::default(),
                    ),
                ),
            ],
            program(
                vec![None, Some(1)].into(),
                2,
                vec![].into(),
                crate::ExecutionDomains::from_parts(
                    vec![
                        crate::ExecutionDomain {
                            id: 0,
                            nodes: vec![crate::NodeId::new(0)].into(),
                            positions: vec![0].into(),
                            predecessors: vec![].into(),
                            successors: vec![1].into(),
                            first_position: 0,
                            snapshot_visibility: crate::OutputVisibility::Borrowed(&[]),
                        },
                        crate::ExecutionDomain {
                            id: 1,
                            nodes: vec![crate::NodeId::new(1)].into(),
                            positions: vec![1].into(),
                            predecessors: vec![0].into(),
                            successors: vec![].into(),
                            first_position: 1,
                            snapshot_visibility: crate::OutputVisibility::Borrowed(&[]),
                        },
                    ]
                    .into(),
                    vec![
                        std::borrow::Cow::Owned(vec![]),
                        std::borrow::Cow::Owned(vec![0]),
                    ]
                    .into(),
                ),
                vec![
                    std::borrow::Cow::Owned(vec![0, 1]),
                    std::borrow::Cow::Owned(vec![]),
                ]
                .into(),
                vec![
                    Vec::new(),
                    vec![crate::FlowDependency {
                        exclusive: false,
                        input: None,
                        source_node: "start".into(),
                        source_output: "item".into(),
                        source_key: "start.item".into(),
                    }],
                ]
                .into_iter()
                .map(std::borrow::Cow::Owned)
                .collect::<Vec<_>>()
                .into(),
            ),
            Default::default(),
        );
        let instance = plan.start().unwrap();

        assert!(
            instance
                .recv()
                .unwrap_err()
                .to_string()
                .contains("future timer")
        );
        assert!(instance.join().is_err());
    }

    #[test]
    fn wide_fan_in_frames_complete_in_message_order() {
        struct Emitter;
        impl EventNode for Emitter {
            fn on_event(
                &mut self,
                event: NodeEvent,
                _: &EventContext<'_>,
            ) -> Result<EventEffects, crate::NodeExecutionError> {
                let emissions = match event {
                    NodeEvent::Input(_) => (0..3)
                        .map(|seed| crate::EventEmission {
                            result: crate::Outputs::from([(
                                "seed".into(),
                                serde_json::json!(seed).into(),
                            )])
                            .into(),
                            batch: None,
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                Ok(EventEffects {
                    emissions,
                    timer: TimerUpdate::Keep,
                })
            }
        }
        struct Forward;
        impl crate::TaskNode for Forward {
            fn execute(
                &self,
                inputs: Inputs,
                _: &mut ExecutionContext,
            ) -> Result<NodeResult, NodeExecutionError> {
                Ok(crate::Outputs::from([("item".into(), inputs["seed"].clone())]).into())
            }
        }
        struct Join;
        impl crate::TaskNode for Join {
            fn execute(
                &self,
                inputs: Inputs,
                _: &mut ExecutionContext,
            ) -> Result<NodeResult, NodeExecutionError> {
                let sum: i64 = ["a", "b", "c", "d"]
                    .iter()
                    .map(|name| inputs[*name].as_i64().unwrap())
                    .sum();
                Ok(crate::Outputs::from([("sum".into(), serde_json::json!(sum).into())]).into())
            }
        }
        fn ports(inputs: &[&'static str], outputs: &[&'static str]) -> crate::NodePorts {
            crate::NodePorts {
                inputs: inputs
                    .iter()
                    .map(|name| crate::PortSpec::new(name, crate::ValueType::Int64, true))
                    .collect(),
                outputs: outputs
                    .iter()
                    .map(|name| crate::PortSpec::new(name, crate::ValueType::Int64, true))
                    .collect(),
            }
        }
        let dependency = |input: &str, source: &str, output: &str| crate::FlowDependency {
            exclusive: false,
            input: Some(input.to_owned().into()),
            source_node: source.to_owned().into(),
            source_output: output.to_owned().into(),
            source_key: format!("{source}.{output}").into(),
        };
        let domain =
            |id: usize,
             node: usize,
             predecessors: Vec<usize>,
             successors: Vec<usize>,
             visibility: &'static [&'static str]| crate::ExecutionDomain {
                id,
                nodes: vec![crate::NodeId::new(node)].into(),
                positions: vec![node].into(),
                predecessors: predecessors.into(),
                successors: successors.into(),
                first_position: node,
                snapshot_visibility: crate::OutputVisibility::Borrowed(visibility),
            };
        let plan = PreparedStream::from_plan(
            StreamExecution {
                limits: Default::default(),
            },
            vec![
                crate::FlowNode::new(
                    "emitter",
                    crate::PreparedNode::from_parts(
                        crate::NodeExecution::Event(Box::new(Emitter)),
                        ports(&[], &["seed"]),
                    ),
                ),
                crate::FlowNode::new(
                    "a",
                    crate::PreparedNode::from_parts(
                        crate::NodeExecution::Task(Box::new(Forward)),
                        ports(&["seed"], &["item"]),
                    ),
                ),
                crate::FlowNode::new(
                    "b",
                    crate::PreparedNode::from_parts(
                        crate::NodeExecution::Task(Box::new(Forward)),
                        ports(&["seed"], &["item"]),
                    ),
                ),
                crate::FlowNode::new(
                    "c",
                    crate::PreparedNode::from_parts(
                        crate::NodeExecution::Task(Box::new(Forward)),
                        ports(&["seed"], &["item"]),
                    ),
                ),
                crate::FlowNode::new(
                    "d",
                    crate::PreparedNode::from_parts(
                        crate::NodeExecution::Task(Box::new(Forward)),
                        ports(&["seed"], &["item"]),
                    ),
                ),
                crate::FlowNode::new(
                    "join",
                    crate::PreparedNode::from_parts(
                        crate::NodeExecution::Task(Box::new(Join)),
                        ports(&["a", "b", "c", "d"], &["sum"]),
                    ),
                ),
            ],
            program(
                vec![None, Some(0)].into(),
                6,
                vec![1].into(),
                crate::ExecutionDomains::from_parts(
                    vec![
                        domain(0, 0, vec![], vec![1, 2, 3, 4], &[]),
                        domain(1, 1, vec![0], vec![5], &["emitter.seed"]),
                        domain(2, 2, vec![0], vec![5], &["emitter.seed"]),
                        domain(3, 3, vec![0], vec![5], &["emitter.seed"]),
                        domain(4, 4, vec![0], vec![5], &["emitter.seed"]),
                        domain(
                            5,
                            5,
                            vec![1, 2, 3, 4],
                            vec![],
                            &["a.item", "b.item", "c.item", "d.item", "emitter.seed"],
                        ),
                    ]
                    .into(),
                    vec![
                        std::borrow::Cow::Owned(vec![]),
                        std::borrow::Cow::Owned(vec![0]),
                        std::borrow::Cow::Owned(vec![0]),
                        std::borrow::Cow::Owned(vec![0]),
                        std::borrow::Cow::Owned(vec![0]),
                        std::borrow::Cow::Owned(vec![0, 1, 2, 3, 4]),
                    ]
                    .into(),
                ),
                vec![
                    std::borrow::Cow::Owned(vec![0]),
                    std::borrow::Cow::Owned(vec![1, 2, 3, 4, 5]),
                ]
                .into(),
                vec![
                    Vec::new(),
                    vec![dependency("seed", "emitter", "seed")],
                    vec![dependency("seed", "emitter", "seed")],
                    vec![dependency("seed", "emitter", "seed")],
                    vec![dependency("seed", "emitter", "seed")],
                    vec![
                        dependency("a", "a", "item"),
                        dependency("b", "b", "item"),
                        dependency("c", "c", "item"),
                        dependency("d", "d", "item"),
                    ],
                ]
                .into_iter()
                .map(std::borrow::Cow::Owned)
                .collect::<Vec<_>>()
                .into(),
            ),
            Default::default(),
        );
        let instance = plan.start().unwrap();

        for expected in [0, 4, 8] {
            let output = instance.recv().unwrap().expect("frame output");
            assert_eq!(output.outputs["sum"].as_i64(), Some(expected));
        }
        assert!(instance.recv().unwrap().is_none());
        let summary = instance.join().unwrap();
        assert_eq!(summary.completed_frames, 4);
    }
}
