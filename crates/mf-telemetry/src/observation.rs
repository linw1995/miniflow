//! Caller-owned OTel instrumentation for one synchronous workflow invocation.

use crate::{
    ContractError, Count, INSTRUMENTATION_SCOPE,
    description::WorkflowDescription,
    event::{
        Event, Failure, FailurePhase, FlowOrigin, InputSelection, LifecycleEvent, LoopPassOutcome,
        LoopPathEntry, LoopSummary, NodeIdentity, Outcome, SkipCause,
    },
    identity::{RunId, WorkflowId},
    iteration::{IterationContext, IterationEvent, IterationRecord},
    transport::EventSequence,
    wire::{TraceContext, WireRecord},
};
use opentelemetry::{
    Context, ContextGuard, KeyValue,
    global::BoxedTracer,
    logs::{AnyValue, LogRecord, Logger, LoggerProvider},
    trace::{Status, TraceContextExt, Tracer, TracerProvider},
};
use std::{
    collections::BTreeMap,
    fmt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[path = "stream_observation.rs"]
mod stream_observation;
pub use stream_observation::{StreamCallback, StreamObservation};
use stream_observation::{StreamFrame, StreamInvocation};

#[path = "diagnostics.rs"]
mod diagnostics;
use diagnostics::Diagnostics;

type EmitLog = dyn Fn(&WireRecord) -> Result<(), ContractError> + Send + Sync;
type EmitNestedLog = dyn Fn(NestedLog) + Send + Sync;
type EmitEvent =
    dyn Fn(&'static str, &crate::events::EventRecord, &WorkflowId, RunId) + Send + Sync;
type CollectRecord = Arc<dyn Fn(LocalRecord<'_>) + Send + Sync>;
type FailureState = Option<(Option<String>, Failure)>;

/// Existing execution records, before transport encoding or after receiver admission.
#[derive(Clone, Copy)]
pub enum LocalRecord<'a> {
    Finite(&'a LifecycleEvent),
    Stream(&'a crate::stream::StreamRecord),
    Iteration(RunId, &'a IterationRecord),
}

/// Observe existing execution records in the current observation context and its descendants.
/// The callback must not reenter observation or block execution.
pub fn collect(collect: impl Fn(LocalRecord<'_>) + Send + Sync + 'static) -> ContextGuard {
    Context::current()
        .with_value::<CollectRecord>(Arc::new(collect))
        .attach()
}

/// Run identity attached to the active observation, including inside a snapshot callback.
pub fn current_run_id() -> Option<RunId> {
    Context::current().get::<RunId>().copied()
}

fn emit_local(context: &Context, record: LocalRecord<'_>) {
    if let Some(collect) = context.get::<CollectRecord>() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| collect(record)));
    }
}

struct NestedLog {
    name: &'static str,
    attributes: Vec<(String, AnyValue)>,
    context: Context,
}

struct Backend {
    iteration_invocations: Mutex<EventSequence>,
    tracer: BoxedTracer,
    diagnostics: Option<Diagnostics>,
    emit: Box<EmitLog>,
    emit_nested: Box<EmitNestedLog>,
    emit_event: Box<EmitEvent>,
}

impl Backend {
    fn emit_lifecycle(&self, wire: &WireRecord) -> Result<(), ContractError> {
        if let Some(diagnostics) = &self.diagnostics {
            diagnostics.emit(wire);
        }
        (self.emit)(wire)
    }

    fn finish_diagnostics(&self, workflow_id: &WorkflowId, run_id: RunId) {
        // Exhausted lifecycle counters can prevent terminal record delivery.
        if let Some(diagnostics) = &self.diagnostics {
            diagnostics.finish_run(workflow_id.as_str(), &run_id.to_string());
        }
    }
}

/// Holds instruments obtained from providers owned and shut down by the caller.
#[derive(Clone)]
pub struct Observer(Arc<Backend>);

impl Observer {
    pub fn new<T, L>(traces: &T, logs: &L) -> Self
    where
        T: TracerProvider,
        T::Tracer: Send + Sync + 'static,
        <T::Tracer as Tracer>::Span: Send + Sync + 'static,
        L: LoggerProvider,
        L::Logger: Send + Sync + 'static,
    {
        Self::new_with_verbosity(traces, logs, 0)
    }

    /// Enables local lifecycle diagnostics independently of OTel export.
    pub fn new_with_verbosity<T, L>(traces: &T, logs: &L, verbose: u8) -> Self
    where
        T: TracerProvider,
        T::Tracer: Send + Sync + 'static,
        <T::Tracer as Tracer>::Span: Send + Sync + 'static,
        L: LoggerProvider,
        L::Logger: Send + Sync + 'static,
    {
        let logger = logs.logger(INSTRUMENTATION_SCOPE);
        let nested_logger = logs.logger(crate::iteration::SCOPE);
        let event_logger = logs.logger(crate::events::SCOPE);
        Self(Arc::new(Backend {
            iteration_invocations: Mutex::new(EventSequence::new()),
            tracer: BoxedTracer::new(Box::new(traces.tracer(INSTRUMENTATION_SCOPE))),
            diagnostics: (verbose > 0)
                .then(|| Diagnostics::new(Duration::from_secs(60), verbose.min(3))),
            emit: Box::new(move |wire| {
                let mut record = logger.create_log_record();
                wire.write_to(&mut record)?;
                // Lifecycle delivery is independent of diagnostic filtering and trace sampling.
                if Context::is_current_telemetry_suppressed() {
                    return Ok(());
                }
                // The SDK otherwise injects an invalid current NoopSpan when correlation is absent.
                let _context = wire
                    .trace_context
                    .is_none()
                    .then(|| Context::new().attach());
                logger.emit(record);
                Ok(())
            }),
            emit_event: Box::new(move |name, event, workflow, run| {
                if Context::is_current_telemetry_suppressed() {
                    return;
                }
                let mut record = event_logger.create_log_record();
                if event.write_to(name, workflow, run, &mut record).is_ok() {
                    let _context = event
                        .trace_context
                        .is_none()
                        .then(|| Context::new().attach());
                    event_logger.emit(record);
                }
            }),
            emit_nested: Box::new(move |log| {
                if Context::is_current_telemetry_suppressed() {
                    return;
                }
                let mut record = nested_logger.create_log_record();
                record.set_event_name(log.name);
                record.set_timestamp(SystemTime::now());
                record.set_body(AnyValue::String(log.name.into()));
                let mut attributes = log.attributes;
                if let Some(invocation) = log.context.get::<StreamInvocation>() {
                    if invocation.is_closed() {
                        return;
                    }
                    attributes.extend(invocation.attributes());
                }
                record.add_attributes(attributes);
                let span = log.context.span();
                let correlation = span.span_context();
                if correlation.is_valid() {
                    record.set_trace_context(
                        correlation.trace_id(),
                        correlation.span_id(),
                        Some(correlation.trace_flags()),
                    );
                }
                let _context = (!correlation.is_valid()).then(|| Context::new().attach());
                nested_logger.emit(record);
            }),
        }))
    }

    /// Creates a local observer without SDK providers or export connections.
    pub fn stderr(verbose: u8) -> Self {
        Self::new_with_verbosity(
            &opentelemetry::trace::noop::NoopTracerProvider::new(),
            &opentelemetry::logs::NoopLoggerProvider::new(),
            verbose,
        )
    }

    fn event_context(&self, context: Context, workflow: WorkflowId, run: RunId) -> Context {
        let backend = self.0.clone();
        crate::events::with_emitter(context.with_value(run), move |name, event| {
            (backend.emit_event)(name, event, &workflow, run);
        })
    }

    pub fn start(
        &self,
        workflow_id: WorkflowId,
        run_id: RunId,
        nodes: Vec<NodeIdentity>,
    ) -> Result<RunObservation, ContractError> {
        self.start_inner(workflow_id, run_id, nodes, None)
    }

    pub fn start_with_description(
        &self,
        description: WorkflowDescription,
        run_id: RunId,
    ) -> Result<RunObservation, ContractError> {
        description.validate()?;
        crate::require(
            !description.is_streaming(),
            "Task observation requires a finite description",
        )?;
        let nodes = description
            .nodes
            .iter()
            .map(|node| NodeIdentity {
                id: node.id.clone(),
                kind: node.kind.clone(),
                path: Vec::new(),
            })
            .collect();
        let workflow_id = description.workflow_id.clone();
        let scoped = description.version.supports_loops();
        self.start_inner(workflow_id, run_id, nodes, scoped.then_some(description))
    }

    fn start_inner(
        &self,
        workflow_id: WorkflowId,
        run_id: RunId,
        nodes: Vec<NodeIdentity>,
        description: Option<WorkflowDescription>,
    ) -> Result<RunObservation, ContractError> {
        let sequence = EventSequence::new();
        let mut index = BTreeMap::new();
        for (position, node) in nodes.into_iter().enumerate() {
            crate::require(
                !node.id.trim().is_empty() && !node.kind.trim().is_empty(),
                "blank observation node identity",
            )?;
            crate::require(
                index
                    .insert(node.id.clone(), (Count::try_from(position as i64)?, node))
                    .is_none(),
                "duplicate observation node ID",
            )?;
        }
        let started = Instant::now();
        let parent = Context::current();
        let span = self
            .0
            .tracer
            .span_builder("mf.workflow")
            .with_attributes([
                KeyValue::new("mf.workflow.id", workflow_id.to_string()),
                KeyValue::new("mf.run.id", run_id.to_string()),
            ])
            .start_with_context(&self.0.tracer, &parent);
        let context = self.event_context(parent.with_span(span), workflow_id.clone(), run_id);
        let mut run = RunObservation {
            backend: self.0.clone(),
            workflow_id,
            run_id,
            nodes: Arc::new(index),
            sequence: Some(Arc::new(Mutex::new(sequence))),
            started,
            context,
            description: description.map(Arc::new),
            failure: Arc::new(Mutex::new(None)),
            node_failures: Arc::new(Mutex::new(BTreeMap::new())),
            closed: Arc::new(AtomicBool::new(false)),
            stream: None,
            owner: true,
        };
        run.record(
            Event::WorkflowStarted {
                elapsed_ns: Count::ZERO,
            },
            None,
        );
        Ok(run)
    }
}

pub struct RunObservation {
    backend: Arc<Backend>,
    workflow_id: WorkflowId,
    run_id: RunId,
    nodes: Arc<BTreeMap<String, (Count, NodeIdentity)>>,
    sequence: Option<Arc<Mutex<EventSequence>>>,
    started: Instant,
    context: Context,
    description: Option<Arc<WorkflowDescription>>,
    failure: Arc<Mutex<FailureState>>,
    node_failures: Arc<Mutex<BTreeMap<String, Failure>>>,
    closed: Arc<AtomicBool>,
    stream: Option<Arc<StreamFrame>>,
    owner: bool,
}

impl Clone for RunObservation {
    fn clone(&self) -> Self {
        Self {
            backend: Arc::clone(&self.backend),
            workflow_id: self.workflow_id.clone(),
            run_id: self.run_id,
            nodes: Arc::clone(&self.nodes),
            sequence: self.sequence.clone(),
            started: self.started,
            context: self.context.clone(),
            description: self.description.clone(),
            failure: Arc::clone(&self.failure),
            node_failures: Arc::clone(&self.node_failures),
            closed: Arc::clone(&self.closed),
            stream: self.stream.clone(),
            owner: false,
        }
    }
}

impl fmt::Debug for RunObservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunObservation")
            .field("run_id", &self.run_id)
            .field("closed", &self.closed.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl RunObservation {
    pub fn supports_loops(&self) -> bool {
        self.description.is_some()
    }

    pub fn description(&self) -> Option<&WorkflowDescription> {
        self.description.as_deref()
    }

    /// Validate before executing an observed edge-carried Flow. Foreign or anonymous
    /// prepared values remain executable without observation, but cannot invent a graph.
    pub fn validate_flow_origin(
        &self,
        id: &str,
        current_path: &[LoopPathEntry],
        origin: &FlowOrigin,
    ) -> Result<(), ContractError> {
        let description = self.description.as_ref().ok_or_else(|| {
            crate::invalid("observed Flow invocation requires a workflow description")
        })?;
        let mut path = current_path.to_vec();
        path.push(LoopPathEntry::Flow {
            call_id: id.to_owned(),
            definition: origin.clone(),
        });
        description.scope_definition_path(&path).map(|_| ())
    }

    pub fn enter(&self) -> ContextGuard {
        self.context.clone().attach()
    }

    pub fn iteration_observation(
        &self,
        id: &str,
        scope_key: &str,
        path: &[LoopPathEntry],
        body_nodes: Vec<NodeIdentity>,
    ) -> Option<IterationObservation> {
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        let mut body_path = if path.is_empty() {
            self.nodes.get(id)?;
            Vec::new()
        } else {
            let description = self.description.as_ref()?;
            let static_path = description.scope_definition_path(path).ok()?;
            description
                .body(&static_path)?
                .nodes
                .iter()
                .find(|node| node.id == id)?;
            static_path
        };
        body_path.push(scope_key.to_owned());
        IterationObservation::new(
            Arc::clone(&self.backend),
            self.workflow_id.clone(),
            self.run_id,
            self.description.clone(),
            body_path,
            path.to_vec(),
            Context::current()
                .get::<StreamInvocation>()
                .and_then(|invocation| invocation.parent_invocation()),
            self.started,
            body_nodes,
        )
    }

    fn elapsed(&self) -> Count {
        nanos(self.started.elapsed())
    }

    fn resolve_node(&self, id: &str) -> Option<(Count, NodeIdentity)> {
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        let (position, node) = self.nodes.get(id)?;
        Some((*position, node.clone()))
    }

    pub fn begin_node(&self, id: &str) -> Option<NodeObservation> {
        let (position, node) = self.resolve_node(id)?;
        Some(self.span_for(node, position))
    }

    fn span_for(&self, node: NodeIdentity, position: Count) -> NodeObservation {
        let parent = Context::current();
        let span = self
            .backend
            .tracer
            .span_builder("mf.node")
            .with_attributes([
                KeyValue::new("mf.workflow.id", self.workflow_id.to_string()),
                KeyValue::new("mf.run.id", self.run_id.to_string()),
                KeyValue::new("mf.node.id", node.id.clone()),
                KeyValue::new("mf.node.kind", node.kind.clone()),
            ])
            .start_with_context(&self.backend.tracer, &parent);
        let mut context = parent.with_span(span);
        if let Some(stream) = &self.stream {
            context = stream.attach(context);
        }
        NodeObservation {
            selected_inputs: Vec::new(),
            node,
            position,
            context,
            invoked: None,
            finished: false,
        }
    }

    fn resolve_invocation(
        &self,
        path: Vec<LoopPathEntry>,
        id: &str,
    ) -> Option<(Count, NodeIdentity)> {
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        let description = self.description.as_ref()?;
        let static_path = description.scope_definition_path(&path).ok()?;
        let body = description.body(&static_path)?;
        let position = body.execution_order.iter().position(|node| node == id)?;
        let kind = body.nodes.iter().find(|node| node.id == id)?.kind.clone();
        let position = Count::try_from(position as i64).ok()?;
        Some((
            position,
            NodeIdentity {
                id: id.into(),
                kind,
                path,
            },
        ))
    }

    pub fn begin_invocation(
        &mut self,
        path: Vec<LoopPathEntry>,
        id: &str,
    ) -> Option<NodeObservation> {
        let (position, node) = self.resolve_invocation(path, id)?;
        Some(self.span_for(node, position))
    }

    pub fn node_started(&mut self, step: &mut NodeObservation) {
        step.invoked = Some(Instant::now());
        self.record(
            Event::NodeStarted {
                selected_inputs: step.selected_inputs.clone(),
                node: step.node.clone(),
                position: step.position,
                elapsed_ns: self.elapsed(),
            },
            Some(&step.context),
        );
    }

    pub fn node_succeeded(
        &mut self,
        step: NodeObservation,
        produced_ports: Vec<String>,
        skipped_ports: Vec<String>,
    ) {
        self.node_succeeded_with_loop_summary(step, produced_ports, skipped_ports, None);
    }

    pub fn node_succeeded_with_loop_summary(
        &mut self,
        mut step: NodeObservation,
        produced_ports: Vec<String>,
        skipped_ports: Vec<String>,
        loop_summary: Option<LoopSummary>,
    ) {
        step.finished = true;
        step.context
            .span()
            .set_attribute(KeyValue::new("mf.outcome", "succeeded"));
        let duration_ns = step.invoked.map(|time| nanos(time.elapsed()));
        self.record(
            Event::NodeFinished {
                node: step.node.clone(),
                position: step.position,
                elapsed_ns: self.elapsed(),
                duration_ns,
                outcome: Outcome::Succeeded,
                produced_ports,
                skipped_ports,
                failure: None,
                loop_summary,
            },
            Some(&step.context),
        );
    }

    pub fn node_skipped(
        &mut self,
        mut step: NodeObservation,
        causes: Vec<SkipCause>,
        skipped_ports: Vec<String>,
    ) {
        step.finished = true;
        step.context
            .span()
            .set_attribute(KeyValue::new("mf.outcome", "skipped"));
        self.record(
            Event::NodeSkipped {
                selected_inputs: step.selected_inputs.clone(),
                node: step.node.clone(),
                position: step.position,
                elapsed_ns: self.elapsed(),
                causes,
                skipped_ports,
            },
            Some(&step.context),
        );
    }

    /// Records a conditionally skipped node under the active parent span without creating an `mf.node` span.
    pub fn record_node_skipped(
        &mut self,
        id: &str,
        selected_inputs: Vec<InputSelection>,
        causes: Vec<SkipCause>,
        skipped_ports: Vec<String>,
    ) {
        if let Some((position, node)) = self.resolve_node(id) {
            self.emit_node_skipped(node, position, selected_inputs, causes, skipped_ports);
        }
    }

    /// Records a conditionally skipped scoped node under the active parent span without creating an `mf.node` span.
    pub fn record_invocation_skipped(
        &mut self,
        path: Vec<LoopPathEntry>,
        id: &str,
        selected_inputs: Vec<InputSelection>,
        causes: Vec<SkipCause>,
        skipped_ports: Vec<String>,
    ) {
        if let Some((position, node)) = self.resolve_invocation(path, id) {
            self.emit_node_skipped(node, position, selected_inputs, causes, skipped_ports);
        }
    }

    fn emit_node_skipped(
        &mut self,
        node: NodeIdentity,
        position: Count,
        selected_inputs: Vec<InputSelection>,
        causes: Vec<SkipCause>,
        skipped_ports: Vec<String>,
    ) {
        let mut context = Context::current();
        if let Some(stream) = &self.stream {
            context = stream.attach_without_span(context);
        }
        self.record(
            Event::NodeSkipped {
                selected_inputs,
                node,
                position,
                elapsed_ns: self.elapsed(),
                causes,
                skipped_ports,
            },
            Some(&context),
        );
    }

    pub fn node_failed(&mut self, mut step: NodeObservation, phase: FailurePhase, message: String) {
        step.finished = true;
        let failure = Failure { phase, message };
        mark_failed(&step.context, &failure);
        self.node_failures
            .lock()
            .unwrap()
            .insert(step.node.id.clone(), failure.clone());
        *self.failure.lock().unwrap() = Some((Some(step.node.id.clone()), failure.clone()));
        let duration_ns = step.invoked.map(|time| nanos(time.elapsed()));
        self.record(
            Event::NodeFinished {
                node: step.node.clone(),
                position: step.position,
                elapsed_ns: self.elapsed(),
                duration_ns,
                outcome: Outcome::Failed,
                produced_ports: Vec::new(),
                skipped_ports: Vec::new(),
                failure: Some(failure),
                loop_summary: None,
            },
            Some(&step.context),
        );
    }

    pub fn preparation_failed(&mut self, node_id: &str, message: String) {
        if let Some(step) = self.begin_node(node_id) {
            self.node_failed(step, FailurePhase::Preparation, message);
        } else {
            *self.failure.lock().unwrap() = Some((
                None,
                Failure {
                    phase: FailurePhase::Preparation,
                    message,
                },
            ));
        }
    }

    pub fn preparation_failed_unattributed(&mut self, message: String) {
        *self.failure.lock().unwrap() = Some((
            None,
            Failure {
                phase: FailurePhase::Preparation,
                message,
            },
        ));
    }

    pub fn output_selection_failed(&mut self, message: String) {
        *self.failure.lock().unwrap() = Some((
            None,
            Failure {
                phase: FailurePhase::OutputSelection,
                message,
            },
        ));
    }

    /// Selects the workflow-level failure after concurrent work has settled.
    pub fn select_failure(
        &mut self,
        node_id: Option<String>,
        phase: FailurePhase,
        message: String,
    ) {
        let failure = node_id
            .as_ref()
            .and_then(|node_id| self.node_failures.lock().unwrap().get(node_id).cloned())
            .unwrap_or(Failure { phase, message });
        *self.failure.lock().unwrap() = Some((node_id, failure));
    }

    pub fn call_started(&mut self, path: Vec<LoopPathEntry>) {
        self.record(
            Event::CallStarted {
                path,
                elapsed_ns: self.elapsed(),
            },
            Some(&Context::current()),
        );
    }

    /// Starts a call span and, when supported, its correlated lifecycle boundary.
    pub fn begin_call(
        &mut self,
        call_id: &str,
        path: Vec<LoopPathEntry>,
        target: Option<&FlowOrigin>,
    ) -> Option<CallObservation> {
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        let context = start_call_span(
            &self.backend,
            &self.workflow_id,
            self.run_id,
            call_id,
            target,
        );
        if self.supports_loops() {
            let _guard = context.clone().attach();
            self.call_started(path.clone());
        }
        Some(CallObservation {
            observation: Some(self.clone()),
            path,
            context,
            finished: false,
        })
    }

    pub fn call_finished(&mut self, path: Vec<LoopPathEntry>, failed: bool) {
        self.record(
            Event::CallFinished {
                path,
                elapsed_ns: self.elapsed(),
                outcome: if failed {
                    LoopPassOutcome::Failed
                } else {
                    LoopPassOutcome::Completed
                },
            },
            Some(&Context::current()),
        );
    }

    pub fn loop_pass_started(&mut self, path: Vec<LoopPathEntry>) {
        let current = Context::current();
        self.record(
            Event::LoopPassStarted {
                path,
                elapsed_ns: self.elapsed(),
            },
            Some(&current),
        );
    }

    /// Starts a pass span and, when supported, its correlated lifecycle boundary.
    pub fn begin_loop_pass(&mut self, path: Vec<LoopPathEntry>) -> Option<LoopPassObservation> {
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        let LoopPathEntry::Loop { loop_id, index } = path.last()? else {
            return None;
        };
        let context = start_loop_pass_span(
            &self.backend,
            &self.workflow_id,
            self.run_id,
            loop_id.clone(),
            index.get(),
        );
        if self.supports_loops() {
            let _guard = context.clone().attach();
            self.loop_pass_started(path.clone());
        }
        Some(LoopPassObservation {
            observation: Some(self.clone()),
            path,
            context,
            finished: false,
        })
    }

    pub fn loop_pass_finished(&mut self, path: Vec<LoopPathEntry>, outcome: LoopPassOutcome) {
        let current = Context::current();
        self.record(
            Event::LoopPassFinished {
                path,
                elapsed_ns: self.elapsed(),
                outcome,
            },
            Some(&current),
        );
    }

    /// Ends a handled run. Encoding or delivery failures never become workflow errors.
    pub fn finish(&mut self, error: Option<&dyn fmt::Display>) {
        if self.stream.is_some() {
            self.closed.store(true, Ordering::Release);
            return;
        }
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let failure = error.map(|error| {
            self.failure.lock().unwrap().take().unwrap_or_else(|| {
                (
                    None,
                    Failure {
                        phase: FailurePhase::Preparation,
                        message: error.to_string(),
                    },
                )
            })
        });
        let outcome = if failure.is_some() {
            Outcome::Failed
        } else {
            Outcome::Succeeded
        };
        if let Some((_, failure)) = &failure {
            mark_failed(&self.context, failure);
        } else {
            self.context
                .span()
                .set_attribute(KeyValue::new("mf.outcome", "succeeded"));
        }
        let sequence = self
            .sequence
            .as_ref()
            .expect("finite run has a delivery sequence")
            .lock()
            .unwrap()
            .finish();
        self.backend
            .finish_diagnostics(&self.workflow_id, self.run_id);
        if let Ok(sequence) = sequence {
            let (failure_node_id, failure) = match failure {
                Some((id, failure)) => (id, Some(failure)),
                None => (None, None),
            };
            self.emit(
                sequence,
                Event::WorkflowFinished {
                    elapsed_ns: self.elapsed(),
                    outcome,
                    failure_node_id,
                    failure,
                },
                &self.context,
            );
        }
        self.context.span().end();
    }

    fn record(&mut self, event: Event, context: Option<&Context>) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        if let Some(stream) = &self.stream {
            stream.record(event, context.unwrap_or(&self.context));
            return;
        }
        if let Ok(sequence) = self
            .sequence
            .as_ref()
            .expect("finite run has a delivery sequence")
            .lock()
            .unwrap()
            .reserve()
        {
            self.emit(sequence, event, context.unwrap_or(&self.context));
        }
    }

    fn emit(&self, sequence: Count, event: Event, context: &Context) {
        let span = context.span();
        let correlation = span.span_context();
        let trace_context = correlation.is_valid().then(|| TraceContext {
            trace_id: correlation.trace_id().to_string(),
            span_id: correlation.span_id().to_string(),
            trace_flags: correlation.trace_flags().to_u8(),
        });
        let Ok(timestamp) = SystemTime::now().duration_since(UNIX_EPOCH).map(|value| {
            // All practical timestamps fit the OTel u64 representation.
            value.as_nanos().min(u64::MAX as u128) as u64
        }) else {
            return;
        };
        let event = LifecycleEvent {
            workflow_id: self.workflow_id.clone(),
            run_id: self.run_id,
            sequence,
            event,
        };
        let schema = self
            .description
            .as_ref()
            .map_or(crate::EVENT_SCHEMA_VERSION, |description| {
                description.event_schema_version()
            });
        if let Ok(record) =
            WireRecord::from_event_with_schema(&event, timestamp, trace_context, schema)
        {
            emit_local(context, LocalRecord::Finite(&event));
            let _ = self.backend.emit_lifecycle(&record);
        }
    }
}

fn start_loop_pass_span(
    backend: &Backend,
    workflow_id: &WorkflowId,
    run_id: RunId,
    loop_id: String,
    index: i64,
) -> Context {
    let parent = Context::current();
    let span = backend
        .tracer
        .span_builder("mf.loop.pass")
        .with_attributes([
            KeyValue::new("mf.workflow.id", workflow_id.to_string()),
            KeyValue::new("mf.run.id", run_id.to_string()),
            KeyValue::new("mf.loop.id", loop_id),
            KeyValue::new("mf.loop.index", index),
        ])
        .start_with_context(&backend.tracer, &parent);
    let context = parent.with_span(span);
    if let Some(invocation) = context.get::<StreamInvocation>() {
        invocation.annotate(&context);
    }
    context
}

fn start_call_span(
    backend: &Backend,
    workflow_id: &WorkflowId,
    run_id: RunId,
    call_id: &str,
    target: Option<&FlowOrigin>,
) -> Context {
    let parent = Context::current();
    let mut attributes = vec![
        KeyValue::new("mf.workflow.id", workflow_id.to_string()),
        KeyValue::new("mf.run.id", run_id.to_string()),
        KeyValue::new("mf.call.id", call_id.to_owned()),
    ];
    if let Some(origin) = target {
        attributes.push(KeyValue::new(
            "mf.flow.workflow_id",
            origin.workflow_id.to_string(),
        ));
        if let Ok(path) = serde_json::to_string(&origin.path) {
            attributes.push(KeyValue::new("mf.flow.path", path));
        }
    }
    let span = backend
        .tracer
        .span_builder("mf.call")
        .with_attributes(attributes)
        .start_with_context(&backend.tracer, &parent);
    let context = parent.with_span(span);
    if let Some(invocation) = context.get::<StreamInvocation>() {
        invocation.annotate(&context);
    }
    context
}

/// Owns one Flow call span until it is finished or abandoned.
pub struct CallObservation {
    observation: Option<RunObservation>,
    path: Vec<LoopPathEntry>,
    context: Context,
    finished: bool,
}

impl CallObservation {
    pub fn enter(&self) -> ContextGuard {
        self.context.clone().attach()
    }

    pub fn finish(&mut self, failed: bool) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.context.span().set_attribute(KeyValue::new(
            "mf.outcome",
            if failed { "failed" } else { "succeeded" },
        ));
        if failed {
            self.context
                .span()
                .set_status(Status::error("Flow call failed"));
        }
        if let Some(observation) = self
            .observation
            .as_mut()
            .filter(|observation| observation.supports_loops())
        {
            let _guard = self.context.clone().attach();
            observation.call_finished(self.path.clone(), failed);
        }
        self.context.span().end();
    }
}

impl Drop for CallObservation {
    fn drop(&mut self) {
        if !self.finished {
            self.context
                .span()
                .set_status(Status::error("Flow call observation abandoned"));
            self.context.span().end();
        }
    }
}

/// Owns one Loop pass span until it is finished or abandoned.
pub struct LoopPassObservation {
    observation: Option<RunObservation>,
    path: Vec<LoopPathEntry>,
    context: Context,
    finished: bool,
}

impl LoopPassObservation {
    pub fn enter(&self) -> ContextGuard {
        self.context.clone().attach()
    }

    pub fn finish(&mut self, outcome: LoopPassOutcome) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.context.span().set_attribute(KeyValue::new(
            "mf.loop.outcome",
            match outcome {
                LoopPassOutcome::Completed => "completed",
                LoopPassOutcome::Exit => "exit",
                LoopPassOutcome::Failed => "failed",
            },
        ));
        if outcome == LoopPassOutcome::Failed {
            self.context
                .span()
                .set_status(Status::error("Loop pass failed"));
        }
        if let Some(observation) = self
            .observation
            .as_mut()
            .filter(|observation| observation.supports_loops())
        {
            let _guard = self.context.clone().attach();
            observation.loop_pass_finished(self.path.clone(), outcome);
        }
        self.context.span().end();
    }
}

impl Drop for LoopPassObservation {
    fn drop(&mut self) {
        if !self.finished {
            self.context
                .span()
                .set_status(Status::error("Loop pass observation abandoned"));
            self.context.span().end();
        }
    }
}

impl Drop for RunObservation {
    fn drop(&mut self) {
        if self.stream.is_some() {
            return;
        }
        if self.owner && !self.closed.load(Ordering::Acquire) {
            self.backend
                .finish_diagnostics(&self.workflow_id, self.run_id);
            // An abandoned scope has no trustworthy terminal event, including during unwinding.
            self.context
                .span()
                .set_status(Status::error("workflow observation scope abandoned"));
            self.context.span().end();
        }
    }
}

pub struct NodeObservation {
    selected_inputs: Vec<InputSelection>,
    node: NodeIdentity,
    position: Count,
    context: Context,
    invoked: Option<Instant>,
    finished: bool,
}

impl NodeObservation {
    pub fn set_input_selections(&mut self, selections: Vec<InputSelection>) {
        self.selected_inputs = selections;
    }
    pub fn enter(&self) -> ContextGuard {
        self.context.clone().attach()
    }
}

impl Drop for NodeObservation {
    fn drop(&mut self) {
        if !self.finished
            && let Some(invocation) = self.context.get::<StreamInvocation>()
        {
            invocation.abandoned(&self.node, self.position, self.invoked, &self.context);
        }
        self.context.span().end();
    }
}

struct IterationScope {
    description: Option<Arc<WorkflowDescription>>,
    invocation: Count,
    path: Vec<String>,
    parent_path: Vec<LoopPathEntry>,
    parent_stream_invocation: Option<u64>,
    started: Instant,
    sequence: Mutex<EventSequence>,
}

impl IterationScope {
    fn attach(
        &self,
        path: &[String],
        body_scope: &[LoopPathEntry],
        index: i64,
        terminal: bool,
        attributes: &mut Vec<(String, AnyValue)>,
    ) -> Option<IterationContext> {
        let mut counter = self
            .sequence
            .lock()
            .expect("iteration counter was not poisoned");
        let sequence = if terminal {
            counter.finish()
        } else {
            counter.reserve()
        };
        let Ok(sequence) = sequence else {
            return None;
        };
        let elapsed_ns = nanos(self.started.elapsed());
        drop(counter);
        let context = IterationContext {
            invocation: self.invocation,
            iteration_path: self.path.clone(),
            body_path: path.to_vec(),
            parent_path: self.parent_path.clone(),
            parent_stream_invocation: self.parent_stream_invocation,
            index: Count::try_from(index).expect("item index is nonnegative"),
            sequence,
            elapsed_ns,
        };
        if body_scope
            .iter()
            .any(|entry| !matches!(entry, LoopPathEntry::Call { .. }))
            || self.parent_path.iter().any(LoopPathEntry::is_flow)
        {
            let detail = crate::iteration::IterationDetailContext {
                context: context.clone(),
                body_scope: body_scope.to_vec(),
            };
            if let Ok(json) = serde_json::to_string(&detail) {
                for (key, value) in attributes.iter_mut() {
                    if key == "mf.schema.version" {
                        *value = AnyValue::Int(2);
                    }
                }
                // Do not send a legacy context that older readers could misattribute.
                attributes.push((
                    crate::iteration::DETAIL_CONTEXT_ATTRIBUTE.into(),
                    AnyValue::String(json.into()),
                ));
            }
        } else if let Ok(json) = serde_json::to_string(&context) {
            attributes.push((
                crate::iteration::CONTEXT_ATTRIBUTE.into(),
                AnyValue::String(json.into()),
            ));
        }
        Some(context)
    }
}

pub struct IterationObservation {
    scope: Arc<IterationScope>,
    backend: Arc<Backend>,
    workflow_id: WorkflowId,
    run_id: RunId,
    iteration_id: String,
    parent: Context,
    body_nodes: Arc<BTreeMap<String, NodeIdentity>>,
}

impl IterationObservation {
    #[allow(clippy::too_many_arguments)]
    fn new(
        backend: Arc<Backend>,
        workflow_id: WorkflowId,
        run_id: RunId,
        description: Option<Arc<WorkflowDescription>>,
        path: Vec<String>,
        parent_path: Vec<LoopPathEntry>,
        parent_stream_invocation: Option<u64>,
        started: Instant,
        body_nodes: Vec<NodeIdentity>,
    ) -> Option<Self> {
        let invocation = backend
            .iteration_invocations
            .lock()
            .expect("iteration allocator was not poisoned")
            .reserve()
            .ok()?;
        let iteration_id = path.last()?.clone();
        let observation = Self {
            scope: Arc::new(IterationScope {
                description,
                invocation,
                path,
                parent_path,
                parent_stream_invocation,
                started,
                sequence: Mutex::new(EventSequence::new()),
            }),
            backend,
            workflow_id,
            run_id,
            iteration_id,
            parent: Context::current(),
            body_nodes: Arc::new(
                body_nodes
                    .into_iter()
                    .map(|node| (node.id.clone(), node))
                    .collect(),
            ),
        };
        Some(observation)
    }

    fn emit_boundary(&self) {
        let mut attributes =
            nested_attributes(&self.workflow_id, self.run_id, &self.iteration_id, 0);
        let _ = self
            .scope
            .attach(&self.scope.path, &[], 0, true, &mut attributes);
        (self.backend.emit_nested)(NestedLog {
            name: "mf.iteration.finished",
            attributes,
            context: self.parent.clone(),
        });
    }

    pub fn begin_item(&self, index: usize) -> Option<ItemObservation> {
        let index = i64::try_from(index).ok()?;
        let span = self
            .backend
            .tracer
            .span_builder("mf.iteration.item")
            .with_attributes([
                KeyValue::new("mf.workflow.id", self.workflow_id.to_string()),
                KeyValue::new("mf.run.id", self.run_id.to_string()),
                KeyValue::new("mf.iteration.id", self.iteration_id.clone()),
                KeyValue::new("mf.iteration.index", index),
            ])
            .start_with_context(&self.backend.tracer, &self.parent);
        let item = ItemObservation {
            scope: Arc::clone(&self.scope),
            backend: Arc::clone(&self.backend),
            workflow_id: self.workflow_id.clone(),
            run_id: self.run_id,
            iteration_id: self.iteration_id.clone(),
            index,
            context: self.parent.with_span(span),
            body_nodes: Arc::clone(&self.body_nodes),
            started: Instant::now(),
            finished: false,
        };
        if let Some(invocation) = item.context.get::<StreamInvocation>() {
            invocation.annotate(&item.context);
        }
        item.emit("mf.iteration.item.started", Vec::new());
        Some(item)
    }
}

impl Drop for IterationObservation {
    fn drop(&mut self) {
        self.emit_boundary();
    }
}

pub struct ItemObservation {
    scope: Arc<IterationScope>,
    backend: Arc<Backend>,
    workflow_id: WorkflowId,
    run_id: RunId,
    iteration_id: String,
    index: i64,
    context: Context,
    body_nodes: Arc<BTreeMap<String, NodeIdentity>>,
    started: Instant,
    finished: bool,
}

impl ItemObservation {
    pub fn enter(&self) -> ContextGuard {
        self.context.clone().attach()
    }

    pub fn body_observation(&self) -> BodyObservation {
        BodyObservation {
            scope: Arc::clone(&self.scope),
            path: self.scope.path.clone(),
            body_scope: Vec::new(),
            scoped: true,
            backend: Arc::clone(&self.backend),
            workflow_id: self.workflow_id.clone(),
            run_id: self.run_id,
            iteration_id: self.iteration_id.clone(),
            index: self.index,
            context: self.context.clone(),
            body_nodes: Arc::clone(&self.body_nodes),
        }
    }

    pub fn finish(&mut self, error: Option<&str>) {
        if self.finished {
            return;
        }
        self.finished = true;
        let mut attributes = vec![(
            "mf.duration.ns".into(),
            AnyValue::Int(nanos(self.started.elapsed()).get()),
        )];
        match error {
            Some(message) => {
                self.context
                    .span()
                    .set_attribute(KeyValue::new("mf.outcome", "failed"));
                self.context
                    .span()
                    .set_status(Status::error(message.to_owned()));
                attributes.push(("mf.outcome".into(), AnyValue::String("failed".into())));
                attributes.push((
                    "mf.failure.message".into(),
                    AnyValue::String(message.to_owned().into()),
                ));
            }
            None => {
                self.context
                    .span()
                    .set_attribute(KeyValue::new("mf.outcome", "succeeded"));
                attributes.push(("mf.outcome".into(), AnyValue::String("succeeded".into())));
            }
        }
        self.emit("mf.iteration.item.finished", attributes);
    }

    fn emit(&self, name: &'static str, attributes: Vec<(String, AnyValue)>) {
        let mut common = nested_attributes(
            &self.workflow_id,
            self.run_id,
            &self.iteration_id,
            self.index,
        );
        let _ = self
            .scope
            .attach(&self.scope.path, &[], self.index, false, &mut common);
        common.extend(attributes);
        (self.backend.emit_nested)(NestedLog {
            name,
            attributes: common,
            context: self.context.clone(),
        });
    }
}

impl Drop for ItemObservation {
    fn drop(&mut self) {
        if !self.finished {
            self.context
                .span()
                .set_status(Status::error("iteration item observation abandoned"));
        }
        self.context.span().end();
    }
}

#[derive(Clone)]
pub struct BodyObservation {
    scope: Arc<IterationScope>,
    path: Vec<String>,
    body_scope: Vec<LoopPathEntry>,
    scoped: bool,
    backend: Arc<Backend>,
    workflow_id: WorkflowId,
    run_id: RunId,
    iteration_id: String,
    index: i64,
    context: Context,
    body_nodes: Arc<BTreeMap<String, NodeIdentity>>,
}

impl fmt::Debug for BodyObservation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BodyObservation")
            .field("run_id", &self.run_id)
            .field("iteration_id", &self.iteration_id)
            .field("index", &self.index)
            .finish_non_exhaustive()
    }
}

impl BodyObservation {
    /// Preserves legacy detail logging when the call's definition ID is unavailable.
    pub fn for_call(&self, nodes: &[NodeIdentity]) -> Self {
        let mut observation = self.for_call_node("", nodes);
        observation.scoped = false;
        observation
    }

    /// Retains the call path so nested body nodes can be observed independently.
    pub fn for_call_node(&self, id: &str, nodes: &[NodeIdentity]) -> Self {
        let mut path = self.path.clone();
        path.push(id.to_owned());
        let mut body_scope = self.body_scope.clone();
        body_scope.push(LoopPathEntry::Call {
            call_id: id.to_owned(),
        });
        Self {
            scoped: self.scoped && !id.trim().is_empty(),
            path,
            body_scope,
            context: Context::current(),
            body_nodes: Arc::new(
                nodes
                    .iter()
                    .cloned()
                    .map(|node| (node.id.clone(), node))
                    .collect(),
            ),
            ..self.clone()
        }
    }

    /// Keeps item/runtime ancestry while jumping to the actual Flow definition.
    /// The caller must obtain this observation before executing the target body.
    pub fn for_flow_node(
        &self,
        id: &str,
        origin: &FlowOrigin,
        nodes: &[NodeIdentity],
    ) -> Result<Self, ContractError> {
        crate::require(
            self.scoped,
            "observed Flow invocation requires a scoped iteration body",
        )?;
        let description = self.scope.description.as_ref().ok_or_else(|| {
            crate::invalid("observed Flow invocation requires a workflow description")
        })?;
        let entry = LoopPathEntry::Flow {
            call_id: id.to_owned(),
            definition: origin.clone(),
        };
        let path = description
            .iteration_scope_definition_path_from(&self.path, std::slice::from_ref(&entry))?;
        let mut body_scope = self.body_scope.clone();
        body_scope.push(entry);
        crate::event::validate_path(&body_scope)?;
        Ok(Self {
            path,
            body_scope,
            context: Context::current(),
            body_nodes: Arc::new(
                nodes
                    .iter()
                    .cloned()
                    .map(|node| (node.id.clone(), node))
                    .collect(),
            ),
            ..self.clone()
        })
    }

    /// Retains item/runtime ancestry across a nested stateful loop pass.
    pub fn for_loop_pass(&self, scope_key: &str, index: usize, nodes: &[NodeIdentity]) -> Self {
        let mut path = self.path.clone();
        path.push(scope_key.to_owned());
        let mut body_scope = self.body_scope.clone();
        body_scope.push(LoopPathEntry::Loop {
            loop_id: scope_key.to_owned(),
            index: Count::try_from(
                i64::try_from(index).expect("loop pass index fits in signed 64-bit range"),
            )
            .expect("loop pass index is nonnegative"),
        });
        Self {
            scoped: self.scoped && !scope_key.trim().is_empty(),
            path,
            body_scope,
            context: Context::current(),
            body_nodes: Arc::new(
                nodes
                    .iter()
                    .cloned()
                    .map(|node| (node.id.clone(), node))
                    .collect(),
            ),
            ..self.clone()
        }
    }

    /// Starts a nested iteration observation inside this item body.
    pub fn iteration_observation(
        &self,
        id: &str,
        scope_key: &str,
        parent_path: &[LoopPathEntry],
        body_nodes: Vec<NodeIdentity>,
    ) -> Option<IterationObservation> {
        if !self.scoped {
            return None;
        }
        let description = self.scope.description.as_ref()?;
        description
            .body(&self.path)?
            .nodes
            .iter()
            .find(|node| node.id == id)?;
        let mut body_path = self.path.clone();
        body_path.push(scope_key.to_owned());
        IterationObservation::new(
            Arc::clone(&self.backend),
            self.workflow_id.clone(),
            self.run_id,
            self.scope.description.clone(),
            body_path,
            parent_path.to_vec(),
            Context::current()
                .get::<StreamInvocation>()
                .and_then(|invocation| invocation.parent_invocation())
                .or(self.scope.parent_stream_invocation),
            self.scope.started,
            body_nodes,
        )
    }

    /// Rebinds this body observation to the currently active OTel span context.
    pub fn rebind_context(&mut self) {
        self.context = Context::current();
    }

    /// Starts a call span inside this iteration body.
    pub fn begin_call(&self, call_id: &str, target: Option<&FlowOrigin>) -> CallObservation {
        let context = start_call_span(
            &self.backend,
            &self.workflow_id,
            self.run_id,
            call_id,
            target,
        );
        CallObservation {
            observation: None,
            path: Vec::new(),
            context,
            finished: false,
        }
    }

    /// Starts a loop pass span inside this iteration body.
    pub fn begin_loop_pass(&self, scope_key: &str, index: usize) -> LoopPassObservation {
        let index = i64::try_from(index).expect("loop pass index fits in signed 64-bit range");
        let context = start_loop_pass_span(
            &self.backend,
            &self.workflow_id,
            self.run_id,
            scope_key.to_owned(),
            index,
        );
        LoopPassObservation {
            observation: None,
            path: Vec::new(),
            context,
            finished: false,
        }
    }

    pub fn begin_node(&self, id: &str) -> Option<BodyNodeObservation> {
        let node = self.body_nodes.get(id)?.clone();
        let span = self
            .backend
            .tracer
            .span_builder("mf.node")
            .with_attributes([
                KeyValue::new("mf.workflow.id", self.workflow_id.to_string()),
                KeyValue::new("mf.run.id", self.run_id.to_string()),
                KeyValue::new("mf.node.id", node.id.clone()),
                KeyValue::new("mf.node.kind", node.kind.clone()),
            ])
            .start_with_context(&self.backend.tracer, &self.context);
        let mut context = self.context.with_span(span);
        if let Some(parent) = self.context.get::<StreamInvocation>() {
            context = parent.child_context(context);
        }
        Some(BodyNodeObservation {
            scope: Arc::clone(&self.scope),
            path: self.path.clone(),
            body_scope: self.body_scope.clone(),
            scoped: self.scoped,
            selected_inputs: Vec::new(),
            backend: Arc::clone(&self.backend),
            workflow_id: self.workflow_id.clone(),
            run_id: self.run_id,
            iteration_id: self.iteration_id.clone(),
            index: self.index,
            node,
            context,
            invoked: None,
            finished: false,
        })
    }

    /// Records a conditionally skipped body node under the active parent span without creating an `mf.node` span.
    pub fn record_node_skipped(
        &self,
        id: &str,
        selected_inputs: Vec<InputSelection>,
        causes: Vec<SkipCause>,
        skipped_ports: Vec<String>,
    ) {
        let Some(node) = self.body_nodes.get(id) else {
            return;
        };
        let node = node.clone();
        let mut context = self.context.clone();
        if let Some(parent) = self.context.get::<StreamInvocation>() {
            context = parent.child_context_without_span(context);
        }
        let observed_node = NodeIdentity {
            path: self.body_scope.clone(),
            ..node.clone()
        };
        let event = IterationEvent::NodeSkipped {
            node: observed_node,
            causes: causes.clone(),
            skipped_ports: skipped_ports.clone(),
        };
        emit_body_node_log(
            &BodyNodeLogContext {
                scope: &self.scope,
                backend: &self.backend,
                workflow_id: &self.workflow_id,
                run_id: self.run_id,
                iteration_id: &self.iteration_id,
                index: self.index,
                path: &self.path,
                body_scope: &self.body_scope,
                scoped: self.scoped,
                node: &node,
                selected_inputs: &selected_inputs,
                context: &context,
            },
            "mf.iteration.node.skipped",
            skipped_body_node_attributes(causes, skipped_ports),
            event,
        );
    }
}

pub struct BodyNodeObservation {
    scope: Arc<IterationScope>,
    path: Vec<String>,
    body_scope: Vec<LoopPathEntry>,
    scoped: bool,
    selected_inputs: Vec<InputSelection>,
    backend: Arc<Backend>,
    workflow_id: WorkflowId,
    run_id: RunId,
    iteration_id: String,
    index: i64,
    node: NodeIdentity,
    context: Context,
    invoked: Option<Instant>,
    finished: bool,
}

impl BodyNodeObservation {
    pub fn set_input_selections(&mut self, selections: Vec<InputSelection>) {
        self.selected_inputs = selections;
    }
    pub fn enter(&self) -> ContextGuard {
        self.context.clone().attach()
    }

    fn observed_node(&self) -> NodeIdentity {
        NodeIdentity {
            path: self.body_scope.clone(),
            ..self.node.clone()
        }
    }

    pub fn started(&mut self) {
        self.invoked = Some(Instant::now());
        self.emit(
            "mf.iteration.node.started",
            Vec::new(),
            IterationEvent::NodeStarted {
                node: self.observed_node(),
                selected_inputs: self.selected_inputs.clone(),
            },
        );
    }

    pub fn succeeded(mut self, produced_ports: Vec<String>, skipped_ports: Vec<String>) {
        self.finished = true;
        self.context
            .span()
            .set_attribute(KeyValue::new("mf.outcome", "succeeded"));
        let duration_ns = self.invoked.map(|started| nanos(started.elapsed()));
        let event = IterationEvent::NodeFinished {
            node: self.observed_node(),
            outcome: Outcome::Succeeded,
            duration_ns,
            produced_ports: produced_ports.clone(),
            skipped_ports: skipped_ports.clone(),
            failure: None,
        };
        let mut attributes = vec![("mf.outcome".into(), AnyValue::String("succeeded".into()))];
        if let Some(duration) = duration_ns {
            attributes.push(("mf.duration.ns".into(), AnyValue::Int(duration.get())));
        }
        attributes.push(("mf.produced.ports".into(), port_names(produced_ports)));
        attributes.push(("mf.skipped.ports".into(), port_names(skipped_ports)));
        self.emit("mf.iteration.node.finished", attributes, event);
    }

    pub fn skipped(mut self, causes: Vec<SkipCause>, skipped_ports: Vec<String>) {
        self.finished = true;
        self.context
            .span()
            .set_attribute(KeyValue::new("mf.outcome", "skipped"));
        let event = IterationEvent::NodeSkipped {
            node: self.observed_node(),
            causes: causes.clone(),
            skipped_ports: skipped_ports.clone(),
        };
        self.emit(
            "mf.iteration.node.skipped",
            skipped_body_node_attributes(causes, skipped_ports),
            event,
        );
    }

    pub fn failed(mut self, phase: FailurePhase, message: String) {
        self.finished = true;
        let failure = Failure {
            phase,
            message: message.clone(),
        };
        let duration_ns = self.invoked.map(|started| nanos(started.elapsed()));
        let event = IterationEvent::NodeFinished {
            node: self.observed_node(),
            outcome: Outcome::Failed,
            duration_ns,
            produced_ports: Vec::new(),
            skipped_ports: Vec::new(),
            failure: Some(failure.clone()),
        };
        mark_failed(&self.context, &failure);
        let mut attributes = vec![
            ("mf.outcome".into(), AnyValue::String("failed".into())),
            (
                "mf.failure.phase".into(),
                AnyValue::String(phase_name(phase).into()),
            ),
            (
                "mf.failure.message".into(),
                AnyValue::String(message.into()),
            ),
        ];
        if let Some(duration) = duration_ns {
            attributes.push(("mf.duration.ns".into(), AnyValue::Int(duration.get())));
        }
        self.emit("mf.iteration.node.finished", attributes, event);
    }

    fn emit(&self, name: &'static str, attributes: Vec<(String, AnyValue)>, event: IterationEvent) {
        emit_body_node_log(
            &BodyNodeLogContext {
                scope: &self.scope,
                backend: &self.backend,
                workflow_id: &self.workflow_id,
                run_id: self.run_id,
                iteration_id: &self.iteration_id,
                index: self.index,
                path: &self.path,
                body_scope: &self.body_scope,
                scoped: self.scoped,
                node: &self.node,
                selected_inputs: &self.selected_inputs,
                context: &self.context,
            },
            name,
            attributes,
            event,
        );
    }
}

struct BodyNodeLogContext<'a> {
    scope: &'a IterationScope,
    backend: &'a Backend,
    workflow_id: &'a WorkflowId,
    run_id: RunId,
    iteration_id: &'a str,
    index: i64,
    path: &'a [String],
    body_scope: &'a [LoopPathEntry],
    scoped: bool,
    node: &'a NodeIdentity,
    selected_inputs: &'a [InputSelection],
    context: &'a Context,
}

fn skipped_body_node_attributes(
    causes: Vec<SkipCause>,
    skipped_ports: Vec<String>,
) -> Vec<(String, AnyValue)> {
    vec![
        ("mf.outcome".into(), AnyValue::String("skipped".into())),
        ("mf.skipped.ports".into(), port_names(skipped_ports)),
        (
            "mf.skip.causes".into(),
            AnyValue::ListAny(Box::new(
                causes
                    .into_iter()
                    .map(|cause| {
                        let fields = match cause {
                            SkipCause::Output {
                                source_node,
                                source_output,
                            } => vec![
                                ("source_node".into(), AnyValue::String(source_node.into())),
                                (
                                    "source_output".into(),
                                    AnyValue::String(source_output.into()),
                                ),
                            ],
                            SkipCause::NodeSuccess { node_success } => {
                                vec![("node_success".into(), AnyValue::String(node_success.into()))]
                            }
                        };
                        AnyValue::Map(Box::new(fields.into_iter().collect()))
                    })
                    .collect(),
            )),
        ),
    ]
}

fn emit_body_node_log(
    log: &BodyNodeLogContext<'_>,
    name: &'static str,
    attributes: Vec<(String, AnyValue)>,
    event: IterationEvent,
) {
    let mut common = nested_attributes(log.workflow_id, log.run_id, log.iteration_id, log.index);
    common.push((
        "mf.node.id".into(),
        AnyValue::String(log.node.id.clone().into()),
    ));
    common.push((
        "mf.node.kind".into(),
        AnyValue::String(log.node.kind.clone().into()),
    ));
    if !log.selected_inputs.is_empty() {
        common.push((
            "mf.input.selections".into(),
            AnyValue::ListAny(Box::new(
                log.selected_inputs
                    .iter()
                    .map(|selection| {
                        AnyValue::Map(Box::new(
                            [
                                (
                                    "input".into(),
                                    AnyValue::String(selection.input.clone().into()),
                                ),
                                (
                                    "source_node".into(),
                                    AnyValue::String(selection.source_node.clone().into()),
                                ),
                                (
                                    "source_output".into(),
                                    AnyValue::String(selection.source_output.clone().into()),
                                ),
                            ]
                            .into_iter()
                            .collect(),
                        ))
                    })
                    .collect(),
            )),
        ));
    }
    let context = log
        .scoped
        .then(|| {
            log.scope
                .attach(log.path, log.body_scope, log.index, false, &mut common)
        })
        .flatten();
    common.extend(attributes);
    if let Some(context) = context {
        emit_local(
            log.context,
            LocalRecord::Iteration(
                log.run_id,
                &IterationRecord {
                    context,
                    event,
                    correlation: None,
                },
            ),
        );
    }
    (log.backend.emit_nested)(NestedLog {
        name,
        attributes: common,
        context: log.context.clone(),
    });
}

impl Drop for BodyNodeObservation {
    fn drop(&mut self) {
        if !self.finished {
            self.context
                .span()
                .set_status(Status::error("iteration body node observation abandoned"));
        }
        self.context.span().end();
    }
}

fn nested_attributes(
    workflow_id: &WorkflowId,
    run_id: RunId,
    iteration_id: &str,
    index: i64,
) -> Vec<(String, AnyValue)> {
    vec![
        ("mf.schema.version".into(), AnyValue::Int(1)),
        (
            "mf.workflow.id".into(),
            AnyValue::String(workflow_id.to_string().into()),
        ),
        (
            "mf.run.id".into(),
            AnyValue::String(run_id.to_string().into()),
        ),
        (
            "mf.iteration.id".into(),
            AnyValue::String(iteration_id.to_owned().into()),
        ),
        ("mf.iteration.index".into(), AnyValue::Int(index)),
    ]
}

fn port_names(names: Vec<String>) -> AnyValue {
    AnyValue::ListAny(Box::new(
        names
            .into_iter()
            .map(|name| AnyValue::String(name.into()))
            .collect(),
    ))
}

fn nanos(duration: Duration) -> Count {
    Count::try_from(duration.as_nanos().min(i64::MAX as u128) as i64)
        .expect("duration is clamped to the signed range")
}

fn mark_failed(context: &Context, failure: &Failure) {
    context
        .span()
        .set_attribute(KeyValue::new("mf.outcome", "failed"));
    let phase = phase_name(failure.phase);
    context
        .span()
        .set_attribute(KeyValue::new("mf.failure.phase", phase));
    context
        .span()
        .set_status(Status::error(failure.message.clone()));
}

fn phase_name(phase: FailurePhase) -> &'static str {
    match phase {
        FailurePhase::Preparation => "preparation",
        FailurePhase::Dependency => "dependency",
        FailurePhase::Execution => "execution",
        FailurePhase::Publication => "publication",
        FailurePhase::OutputSelection => "output_selection",
    }
}

#[cfg(test)]
mod flow_iteration_tests {
    use super::*;

    #[test]
    fn extended_item_context_emits_runtime_frames_without_a_misleading_legacy_context() {
        let origin = FlowOrigin {
            workflow_id: WorkflowId::try_from(format!("sha256:{}", "a".repeat(64))).unwrap(),
            path: vec!["producer".into()],
        };
        let scope = IterationScope {
            description: None,
            invocation: Count::try_from(1).unwrap(),
            path: vec!["each".into()],
            parent_path: vec![],
            parent_stream_invocation: Some(9),
            started: Instant::now(),
            sequence: Mutex::new(EventSequence::new()),
        };
        let body_scope = vec![LoopPathEntry::Flow {
            call_id: "invoke".into(),
            definition: origin.clone(),
        }];
        let mut attributes = vec![("mf.schema.version".into(), AnyValue::Int(1))];
        scope.attach(&origin.path, &body_scope, 3, false, &mut attributes);
        assert!(
            !attributes
                .iter()
                .any(|(key, _)| key == crate::iteration::CONTEXT_ATTRIBUTE)
        );
        assert!(attributes.iter().any(|(key, value)| key == "mf.schema.version" && matches!(value, AnyValue::Int(2))));
        let encoded = attributes
            .iter()
            .find_map(|(key, value)| match value {
                AnyValue::String(value) if key == crate::iteration::DETAIL_CONTEXT_ATTRIBUTE => {
                    Some(value.to_string())
                }
                _ => None,
            })
            .unwrap();
        let detail = crate::iteration::IterationDetailContext::from_json(&encoded).unwrap();
        assert_eq!(detail.body_scope, body_scope);
        assert_eq!(detail.context.body_path, origin.path);
        assert_eq!(detail.context.iteration_path, ["each"]);
        assert_eq!(detail.context.index.get(), 3);
        assert_eq!(detail.context.parent_stream_invocation, Some(9));
    }

    #[test]
    fn local_body_records_match_exported_runtime_paths_and_outcomes() {
        use std::sync::atomic::AtomicUsize;

        let exported = Arc::new(AtomicUsize::new(0));
        let collected = Arc::new(Mutex::new(Vec::new()));
        let local = Arc::clone(&collected);
        let _collect = collect(move |record| {
            if let LocalRecord::Iteration(_, record) = record {
                local.lock().unwrap().push(record.clone());
            }
        });
        let exported_nested = Arc::clone(&exported);
        let backend = Arc::new(Backend {
            iteration_invocations: Mutex::new(EventSequence::new()),
            tracer: opentelemetry::global::tracer("iteration-local-test"),
            diagnostics: None,
            emit: Box::new(|_| Ok(())),
            emit_event: Box::new(|_, _, _, _| {}),
            emit_nested: Box::new(move |_| {
                exported_nested.fetch_add(1, Ordering::SeqCst);
            }),
        });
        let run = RunId::new();
        let workflow = WorkflowId::try_from(format!("sha256:{}", "a".repeat(64))).unwrap();
        let scope = Arc::new(IterationScope {
            description: None,
            invocation: Count::try_from(1).unwrap(),
            path: vec!["each".into()],
            parent_path: vec![],
            parent_stream_invocation: None,
            started: Instant::now(),
            sequence: Mutex::new(EventSequence::new()),
        });
        let body_scope = vec![LoopPathEntry::Call {
            call_id: "selected".into(),
        }];
        let node = || BodyNodeObservation {
            scope: Arc::clone(&scope),
            path: vec!["each".into(), "selected".into()],
            body_scope: body_scope.clone(),
            scoped: true,
            selected_inputs: Vec::new(),
            backend: Arc::clone(&backend),
            workflow_id: workflow.clone(),
            run_id: run,
            iteration_id: "each".into(),
            index: 0,
            node: NodeIdentity {
                id: "work".into(),
                kind: "test".into(),
                path: Vec::new(),
            },
            context: Context::current(),
            invoked: None,
            finished: false,
        };
        let mut succeeded = node();
        succeeded.started();
        succeeded.succeeded(vec!["result".into()], Vec::new());
        let mut failed = node();
        failed.started();
        failed.failed(FailurePhase::Execution, "failed".into());
        node().skipped(Vec::new(), Vec::new());

        assert_eq!(exported.load(Ordering::SeqCst), 5);
        let records = collected.lock().unwrap();
        assert_eq!(records.len(), 5);
        assert!(records.iter().all(|record| {
            record.event.node().unwrap().path == body_scope
                && record.context.body_path == ["each", "selected"]
        }));
        assert!(matches!(
            records[0].event,
            IterationEvent::NodeStarted { .. }
        ));
        assert!(matches!(
            records[1].event,
            IterationEvent::NodeFinished {
                outcome: Outcome::Succeeded,
                ..
            }
        ));
        assert!(matches!(
            records[2].event,
            IterationEvent::NodeStarted { .. }
        ));
        assert!(matches!(
            records[3].event,
            IterationEvent::NodeFinished {
                outcome: Outcome::Failed,
                ..
            }
        ));
        assert!(matches!(
            records[4].event,
            IterationEvent::NodeSkipped { .. }
        ));
    }
}
