use super::*;
use crate::stream::{
    StreamCounts, StreamEvent, StreamFailure, StreamIdentity, StreamMessage, StreamOutcome,
    StreamPayload, StreamRecord, StreamTrigger,
};
use std::sync::Mutex;

struct Counters {
    sequence: EventSequence,
    invocation: u64,
    closed: bool,
    exhausted: bool,
}
struct StreamInner {
    backend: Arc<Backend>,
    description: Arc<WorkflowDescription>,
    nodes: Arc<BTreeMap<String, (Count, NodeIdentity)>>,
    run_id: RunId,
    started: Instant,
    context: Context,
    counters: Mutex<Counters>,
}

#[derive(Clone)]
pub struct StreamObservation(Arc<StreamInner>);

impl fmt::Debug for StreamObservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamObservation")
            .field("run_id", &self.0.run_id)
            .finish_non_exhaustive()
    }
}

impl Observer {
    pub fn start_stream(
        &self,
        description: WorkflowDescription,
        run_id: RunId,
    ) -> Result<StreamObservation, ContractError> {
        description.validate()?;
        snafu::ensure!(
            description.is_streaming(),
            crate::InvalidSnafu {
                message: "stream observation requires a streaming description",
            }
        );
        let parent = Context::current();
        let span = self
            .0
            .tracer
            .span_builder("mf.workflow")
            .with_attributes([
                KeyValue::new("mf.workflow.id", description.workflow_id.to_string()),
                KeyValue::new("mf.run.id", run_id.to_string()),
            ])
            .start_with_context(&self.0.tracer, &parent);
        let nodes = Arc::new(
            description
                .nodes
                .iter()
                .enumerate()
                .map(|(position, node)| {
                    (
                        node.id.clone(),
                        (
                            Count::try_from(position as i64).expect("validated description"),
                            NodeIdentity {
                                id: node.id.clone(),
                                kind: node.kind.clone(),
                                path: Vec::new(),
                            },
                        ),
                    )
                })
                .collect(),
        );
        let context = self.event_context(
            parent.with_span(span),
            description.workflow_id.clone(),
            run_id,
        );
        let observation = StreamObservation(Arc::new(StreamInner {
            backend: Arc::clone(&self.0),
            description: Arc::new(description),
            nodes,
            run_id,
            started: Instant::now(),
            context,
            counters: Mutex::new(Counters {
                sequence: EventSequence::new(),
                invocation: 0,
                closed: false,
                exhausted: false,
            }),
        }));
        observation.record(
            StreamPayload::Control(StreamEvent::Started {
                elapsed_ns: Count::ZERO,
            }),
            None,
            None,
            &observation.0.context,
        );
        Ok(observation)
    }
}

impl StreamObservation {
    pub fn enter(&self) -> ContextGuard {
        self.0.context.clone().attach()
    }
    pub fn description(&self) -> &WorkflowDescription {
        &self.0.description
    }
    pub fn elapsed(&self) -> Count {
        nanos(self.0.started.elapsed())
    }

    pub fn startup_frame(&self) -> RunObservation {
        self.frame_inner(None, StreamTrigger::Startup)
    }

    pub fn frame(&self, message: StreamMessage) -> RunObservation {
        self.frame_inner(Some(message), StreamTrigger::Message)
    }

    fn frame_inner(
        &self,
        message: Option<StreamMessage>,
        trigger: StreamTrigger,
    ) -> RunObservation {
        RunObservation {
            backend: Arc::clone(&self.0.backend),
            workflow_id: self.0.description.workflow_id.clone(),
            run_id: self.0.run_id,
            nodes: Arc::clone(&self.0.nodes),
            sequence: None,
            started: self.0.started,
            context: self.0.context.clone(),
            description: Some(Arc::clone(&self.0.description)),
            failure: Arc::new(Mutex::new(None)),
            node_failures: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
            closed: Arc::new(AtomicBool::new(false)),
            stream: Some(Arc::new(StreamFrame {
                observation: self.clone(),
                message,
                trigger,
                emission_count: Arc::new(Mutex::new(None)),
            })),
            owner: true,
        }
    }

    pub fn callback(
        &self,
        node: &str,
        message: Option<StreamMessage>,
        trigger: StreamTrigger,
    ) -> Option<StreamCallback> {
        if self.0.counters.lock().unwrap().closed {
            return None;
        }
        let run = self.frame_inner(message, trigger);
        let _parent = run.enter();
        let step = run.begin_node(node)?;
        Some(StreamCallback {
            run,
            step: Some(step),
        })
    }

    /// Records a conditionally skipped node under the workflow span without creating an `mf.node` span.
    pub fn record_node_skipped(
        &self,
        node: &str,
        message: Option<StreamMessage>,
        trigger: StreamTrigger,
        selected_inputs: Vec<crate::event::InputSelection>,
        causes: Vec<SkipCause>,
    ) {
        if self.0.counters.lock().unwrap().closed {
            return;
        }
        let mut run = self.frame_inner(message, trigger);
        let _parent = run.enter();
        run.record_node_skipped(node, selected_inputs, causes, Vec::new());
    }

    fn invocation(
        &self,
        message: Option<StreamMessage>,
        trigger: StreamTrigger,
        parent: Option<u64>,
    ) -> Option<StreamInvocation> {
        let mut counters = self.0.counters.lock().unwrap();
        if counters.closed || counters.exhausted {
            return None;
        }
        let id = counters.invocation;
        let Some(next) = id.checked_add(1) else {
            counters.exhausted = true;
            return None;
        };
        counters.invocation = next;
        Some(StreamInvocation {
            observation: self.clone(),
            identity: StreamIdentity {
                invocation: id,
                message,
                trigger,
                parent,
            },
        })
    }

    fn record(
        &self,
        payload: StreamPayload,
        identity: Option<StreamIdentity>,
        emission_count: Option<Count>,
        context: &Context,
    ) {
        let mut counters = self.0.counters.lock().unwrap();
        if counters.closed || counters.exhausted {
            return;
        }
        let Ok(sequence) = counters.sequence.reserve() else {
            counters.exhausted = true;
            return;
        };
        self.emit(sequence, payload, identity, emission_count, context);
    }

    fn emit(
        &self,
        sequence: Count,
        payload: StreamPayload,
        identity: Option<StreamIdentity>,
        emission_count: Option<Count>,
        context: &Context,
    ) {
        let span = context.span();
        let correlation = span.span_context();
        let trace = correlation.is_valid().then(|| TraceContext {
            trace_id: correlation.trace_id().to_string(),
            span_id: correlation.span_id().to_string(),
            trace_flags: correlation.trace_flags().to_u8(),
        });
        let Ok(time) = SystemTime::now().duration_since(UNIX_EPOCH) else {
            return;
        };
        let record = StreamRecord {
            workflow_id: self.0.description.workflow_id.clone(),
            run_id: self.0.run_id,
            sequence,
            identity,
            payload,
            emission_count,
        };
        if let Ok(wire) = record.to_wire_with_schema(
            time.as_nanos().min(u64::MAX as u128) as u64,
            trace,
            self.0.description.event_schema_version(),
        ) {
            emit_local(context, LocalRecord::Stream(&record));
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.0.backend.emit_lifecycle(&wire)
            }));
        }
    }

    pub fn finish(&self, counts: StreamCounts, failure: Option<StreamFailure>) {
        let mut counters = self.0.counters.lock().unwrap();
        if counters.closed {
            return;
        }
        counters.closed = true;
        self.0
            .backend
            .finish_diagnostics(&self.0.description.workflow_id, self.0.run_id);
        let outcome = if failure.is_some() {
            StreamOutcome::Failed
        } else {
            StreamOutcome::Succeeded
        };
        if let Some(failure) = &failure {
            self.0
                .context
                .span()
                .set_status(Status::error(failure.message.clone()));
        }
        self.0.context.span().set_attribute(KeyValue::new(
            "mf.outcome",
            match outcome {
                StreamOutcome::Succeeded => "succeeded",
                StreamOutcome::Failed => "failed",
            },
        ));
        if !counters.exhausted
            && let Ok(sequence) = counters.sequence.finish()
        {
            self.emit(
                sequence,
                StreamPayload::Control(StreamEvent::Finished {
                    elapsed_ns: self.elapsed(),
                    outcome,
                    counts,
                    failure,
                }),
                None,
                None,
                &self.0.context,
            );
        }
        self.0.context.span().end();
    }

    pub fn preparation_failed(&self, message: impl Into<String>) {
        self.finish(
            StreamCounts::default(),
            Some(StreamFailure {
                phase: "preparation".into(),
                message: message.into(),
                node: None,
            }),
        );
    }
}

impl Drop for StreamInner {
    fn drop(&mut self) {
        if !self.counters.get_mut().unwrap().closed {
            self.backend
                .finish_diagnostics(&self.description.workflow_id, self.run_id);
            self.context
                .span()
                .set_status(Status::error("stream observation abandoned"));
            self.context.span().end();
        }
    }
}

#[derive(Clone)]
pub(super) struct StreamFrame {
    observation: StreamObservation,
    message: Option<StreamMessage>,
    trigger: StreamTrigger,
    emission_count: Arc<Mutex<Option<Count>>>,
}

impl StreamFrame {
    pub(super) fn attach(&self, context: Context) -> Context {
        let parent = context
            .get::<StreamInvocation>()
            .filter(|invocation| Arc::ptr_eq(&invocation.observation.0, &self.observation.0))
            .map(|invocation| invocation.identity.invocation);
        match self
            .observation
            .invocation(self.message, self.trigger, parent)
        {
            Some(invocation) => invocation.attach(context),
            None => context,
        }
    }
    pub(super) fn attach_without_span(&self, context: Context) -> Context {
        let parent = context
            .get::<StreamInvocation>()
            .filter(|invocation| Arc::ptr_eq(&invocation.observation.0, &self.observation.0))
            .map(|invocation| invocation.identity.invocation);
        match self
            .observation
            .invocation(self.message, self.trigger, parent)
        {
            Some(invocation) => context.with_value(invocation),
            None => context,
        }
    }
    pub(super) fn record(&self, event: Event, context: &Context) {
        let identity = context
            .get::<StreamInvocation>()
            .map(|invocation| invocation.identity.clone());
        let count = match event {
            Event::NodeFinished {
                outcome: Outcome::Succeeded,
                ..
            } => self
                .emission_count
                .lock()
                .unwrap()
                .or(Some(Count::try_from(1).unwrap())),
            Event::NodeSkipped { .. } => Some(Count::ZERO),
            _ => None,
        };
        self.observation
            .record(StreamPayload::Execution(event), identity, count, context);
    }
}

#[derive(Clone)]
pub(super) struct StreamInvocation {
    observation: StreamObservation,
    identity: StreamIdentity,
}
impl StreamInvocation {
    pub(super) fn parent_invocation(&self) -> Option<u64> {
        self.identity.parent
    }

    fn attach(self, context: Context) -> Context {
        self.annotate(&context);
        context.with_value(self)
    }

    pub(super) fn annotate(&self, context: &Context) {
        for (name, value) in self.attributes() {
            match value {
                AnyValue::String(value) => context
                    .span()
                    .set_attribute(KeyValue::new(name, value.to_string())),
                AnyValue::Int(value) => context.span().set_attribute(KeyValue::new(name, value)),
                _ => {}
            }
        }
    }
    pub(super) fn child_context(&self, context: Context) -> Context {
        match self.observation.invocation(
            self.identity.message,
            if self.identity.message.is_some() {
                StreamTrigger::Message
            } else {
                self.identity.trigger
            },
            Some(self.identity.invocation),
        ) {
            Some(child) => child.attach(context),
            None => context,
        }
    }
    pub(super) fn child_context_without_span(&self, context: Context) -> Context {
        match self.observation.invocation(
            self.identity.message,
            if self.identity.message.is_some() {
                StreamTrigger::Message
            } else {
                self.identity.trigger
            },
            Some(self.identity.invocation),
        ) {
            Some(child) => context.with_value(child),
            None => context,
        }
    }
    pub(super) fn abandoned(
        &self,
        node: &NodeIdentity,
        position: Count,
        invoked: Option<Instant>,
        context: &Context,
    ) {
        let failure = Failure {
            phase: if invoked.is_some() {
                FailurePhase::Execution
            } else {
                FailurePhase::Dependency
            },
            message: "node execution unwound before completion".into(),
        };
        mark_failed(context, &failure);
        self.observation.record(
            StreamPayload::Execution(Event::NodeFinished {
                node: node.clone(),
                position,
                elapsed_ns: self.observation.elapsed(),
                duration_ns: invoked.map(|time| nanos(time.elapsed())),
                outcome: Outcome::Failed,
                produced_ports: Vec::new(),
                skipped_ports: Vec::new(),
                failure: Some(failure),
                loop_summary: None,
            }),
            Some(self.identity.clone()),
            None,
            context,
        );
    }
    pub(super) fn is_closed(&self) -> bool {
        let counters = self.observation.0.counters.lock().unwrap();
        counters.closed || counters.exhausted
    }
    pub(super) fn attributes(&self) -> Vec<(String, AnyValue)> {
        let mut values = vec![(
            "mf.stream.invocation".into(),
            AnyValue::String(self.identity.invocation.to_string().into()),
        )];
        if let Some(message) = self.identity.message {
            values.push((
                "mf.stream.domain".into(),
                AnyValue::Int(message.domain as i64),
            ));
            values.push((
                "mf.stream.message".into(),
                AnyValue::String(message.sequence.to_string().into()),
            ));
        }
        if let Some(parent) = self.identity.parent {
            values.push((
                "mf.stream.parent_invocation".into(),
                AnyValue::String(parent.to_string().into()),
            ));
        }
        values
    }
}

pub struct StreamCallback {
    run: RunObservation,
    step: Option<NodeObservation>,
}
impl StreamCallback {
    pub fn set_input_selections(&mut self, selections: Vec<crate::event::InputSelection>) {
        self.step.as_mut().unwrap().set_input_selections(selections);
    }
    pub fn enter(&self) -> ContextGuard {
        self.step.as_ref().unwrap().enter()
    }
    pub fn started(&mut self) {
        self.run.node_started(self.step.as_mut().unwrap());
    }
    pub fn succeeded(self, emissions: usize, ports: Vec<String>) {
        self.succeeded_with_loop_summary(emissions, ports, None);
    }

    pub fn succeeded_with_loop_summary(
        mut self,
        emissions: usize,
        ports: Vec<String>,
        summary: Option<crate::event::LoopSummary>,
    ) {
        *self
            .run
            .stream
            .as_ref()
            .unwrap()
            .emission_count
            .lock()
            .unwrap() = i64::try_from(emissions)
            .ok()
            .and_then(|value| Count::try_from(value).ok());
        self.run.node_succeeded_with_loop_summary(
            self.step.take().unwrap(),
            ports,
            Vec::new(),
            summary,
        );
    }
    pub fn failed(mut self, phase: FailurePhase, message: String) {
        self.run
            .node_failed(self.step.take().unwrap(), phase, message);
    }
    pub fn skipped(mut self, causes: Vec<SkipCause>) {
        self.run
            .node_skipped(self.step.take().unwrap(), causes, Vec::new());
    }
    pub fn buffered(&self, count: usize) {
        let Ok(count) = i64::try_from(count) else {
            return;
        };
        let Ok(count) = Count::try_from(count) else {
            return;
        };
        self.control(StreamEvent::Buffered {
            node: self.step.as_ref().unwrap().node.clone(),
            item_count: count,
            elapsed_ns: self.run.elapsed(),
        });
    }
    pub fn flushed(&self, output: StreamMessage, count: usize, reason: &str) {
        let Ok(count) = i64::try_from(count) else {
            return;
        };
        let Ok(count) = Count::try_from(count) else {
            return;
        };
        self.control(StreamEvent::Flushed {
            node: self.step.as_ref().unwrap().node.clone(),
            output,
            item_count: count,
            reason: reason.into(),
            elapsed_ns: self.run.elapsed(),
        });
    }
    fn control(&self, event: StreamEvent) {
        let step = self.step.as_ref().unwrap();
        let identity = step
            .context
            .get::<StreamInvocation>()
            .map(|invocation| invocation.identity.clone());
        self.run.stream.as_ref().unwrap().observation.record(
            StreamPayload::Control(event),
            identity,
            None,
            &step.context,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn observation(records: Arc<AtomicUsize>) -> StreamObservation {
        let observer = Observer(Arc::new(Backend {
            iteration_invocations: Mutex::new(EventSequence::new()),
            emit_event: Box::new(|_, _, _, _| {}),
            tracer: opentelemetry::global::tracer("stream-test"),
            diagnostics: None,
            emit: Box::new(move |_| {
                records.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            emit_nested: Box::new(|_| {}),
        }));
        observer
            .start_stream(
                WorkflowDescription {
                    order_edges: Vec::new(),
                    version: crate::description::WorkflowDescriptionVersion::V2026_10_02,
                    workflow_id: WorkflowId::try_from(format!("sha256:{}", "a".repeat(64)))
                        .unwrap(),
                    nodes: vec![crate::description::NodeDescription {
                        id: "%input".into(),
                        kind: "%input".into(),
                    }],
                    data_edges: Vec::new(),
                    control_edges: Vec::new(),
                    execution_order: vec!["%input".into()],
                    execution: None,
                    loop_bodies: Vec::new(),
                    clusters: Vec::new(),
                },
                RunId::new(),
            )
            .unwrap()
    }

    #[test]
    fn local_collection_reuses_existing_records_without_changing_export() {
        let exported = Arc::new(AtomicUsize::new(0));
        let collected = Arc::new(Mutex::new(Vec::new()));
        let local = Arc::clone(&collected);
        let _collect = collect(move |record| {
            if let LocalRecord::Stream(record) = record {
                local.lock().unwrap().push(record.clone());
            }
        });
        let observation = observation(Arc::clone(&exported));
        let mut callback = observation
            .callback(
                "%input",
                Some(StreamMessage {
                    domain: 0,
                    sequence: 0,
                }),
                StreamTrigger::Input,
            )
            .unwrap();
        callback.started();
        callback.succeeded(0, Vec::new());
        observation.finish(StreamCounts::default(), None);
        let collected = collected.lock().unwrap();
        assert_eq!(collected.len(), exported.load(Ordering::SeqCst));
        assert_eq!(collected.len(), 4);
        assert!(
            collected
                .iter()
                .all(|record| record.run_id == observation.0.run_id)
        );
    }

    #[test]
    fn closed_or_exhausted_counters_never_emit_a_false_terminal_boundary() {
        let records = Arc::new(AtomicUsize::new(0));
        let observation = observation(Arc::clone(&records));
        observation
            .0
            .counters
            .lock()
            .unwrap()
            .sequence
            .finish()
            .unwrap();
        let mut callback = observation
            .callback(
                "%input",
                Some(StreamMessage {
                    domain: 0,
                    sequence: 0,
                }),
                StreamTrigger::Input,
            )
            .unwrap();
        callback.started();
        callback.succeeded(0, Vec::new());
        observation.finish(StreamCounts::default(), None);
        assert_eq!(records.load(Ordering::SeqCst), 1);
        assert!(
            observation
                .0
                .counters
                .lock()
                .unwrap()
                .sequence
                .reserve()
                .is_err()
        );

        let records = Arc::new(AtomicUsize::new(0));
        let observation = self::observation(Arc::clone(&records));
        observation.0.counters.lock().unwrap().invocation = u64::MAX;
        assert!(
            observation
                .invocation(None, StreamTrigger::Timer, None)
                .is_none()
        );
        observation.finish(StreamCounts::default(), None);
        assert_eq!(records.load(Ordering::SeqCst), 1);
        assert_eq!(observation.0.counters.lock().unwrap().invocation, u64::MAX);
    }
}
