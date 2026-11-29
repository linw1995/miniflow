use crate::{
    DefinitionId, ExecutionContext, Flow, FlowOutputs, NodeIdentity, PortSpec, WorkflowInputSchema,
    WorkflowRunError,
};
use snafu::{ResultExt, Snafu};
use std::sync::{Arc, OnceLock, mpsc};

#[derive(Debug, Snafu)]
enum ForwardingError {
    #[snafu(display("subgraph stream forwarding channel closed: {source}"))]
    Send { source: mpsc::SendError<()> },
    #[snafu(display("subgraph stream acknowledgement closed: {source}"))]
    Acknowledge { source: mpsc::RecvError },
    #[snafu(display("could not start subgraph stream coordinator: {source}"))]
    Coordinator { source: std::io::Error },
}

struct Emission {
    result: crate::NodeResult,
    acknowledge: mpsc::SyncSender<Result<(), crate::StreamError>>,
}

/// A cloneable producer endpoint for concurrent prepared-body invocations.
///
/// Each send waits until the caller-owned sink has accepted or rejected the emission.
/// Delivery failures are propagated to the producer and cancel the enclosing execution.
#[derive(Clone)]
pub struct SubgraphStreamSender {
    id: crate::DefinitionId,
    sender: mpsc::SyncSender<Emission>,
    cancellation: crate::StreamCancellation,
}

impl crate::EmissionSink for SubgraphStreamSender {
    fn send(&mut self, result: crate::NodeResult) -> Result<(), crate::StreamError> {
        let result: Result<(), crate::NodeExecutionError> = (|| {
            let (acknowledge, reply) = mpsc::sync_channel(0);
            self.sender
                .send(Emission {
                    result,
                    acknowledge,
                })
                // A disconnected channel needs no payload in its diagnostic.
                .map_err(|_| mpsc::SendError(()))
                .context(SendSnafu)
                .boxed()?;
            reply.recv().context(AcknowledgeSnafu).boxed()??;
            Ok(())
        })();
        result
            .context(crate::StreamProducerSnafu {
                definition_id: self.id.clone(),
            })
            .inspect_err(|error| self.cancellation.cancel(error.clone()))
    }
}

/// Forwards prepared-body emissions through one caller-owned sink.
///
/// Use this sink directly for sequential bodies. Concurrent bodies can call
/// [`SubgraphStream::forward`] and clone the supplied [`SubgraphStreamSender`]
/// for their workers. In both modes, delivery failures cancel the enclosing
/// execution instead of becoming recoverable body or item failures.
pub struct SubgraphStream<'a> {
    id: crate::DefinitionId,
    sink: &'a mut dyn crate::EmissionSink,
    cancellation: crate::StreamCancellation,
}

impl<'a> SubgraphStream<'a> {
    pub fn new(
        id: impl Into<crate::DefinitionId>,
        context: &ExecutionContext,
        sink: &'a mut dyn crate::EmissionSink,
    ) -> Self {
        Self {
            id: id.into(),
            sink,
            cancellation: context.cancellation(),
        }
    }

    /// Fans concurrent producers into the borrowed sink on the calling thread.
    ///
    /// The rendezvous channel preserves backpressure without buffering a body's
    /// complete stream. Producer and coordinator panics retain their normal unwind.
    pub fn forward<T>(
        &mut self,
        run: impl FnOnce(SubgraphStreamSender) -> Result<T, crate::NodeExecutionError> + Send,
    ) -> Result<T, crate::NodeExecutionError>
    where
        T: Send,
    {
        std::thread::scope(|scope| {
            let (sender, receiver) = mpsc::sync_channel::<Emission>(0);
            let sender = SubgraphStreamSender {
                id: self.id.clone(),
                sender,
                cancellation: self.cancellation.clone(),
            };
            let worker = std::thread::Builder::new()
                .name(format!("subgraph-stream-{}", self.id))
                .spawn_scoped(scope, || run(sender))
                .context(CoordinatorSnafu)
                .boxed()?;
            for emission in receiver {
                let result = crate::EmissionSink::send(self, emission.result);
                let _ = emission.acknowledge.send(result);
            }
            worker
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    }
}

impl crate::EmissionSink for SubgraphStream<'_> {
    fn is_connected(&self) -> bool {
        self.sink.is_connected()
    }

    fn send(&mut self, result: crate::NodeResult) -> Result<(), crate::StreamError> {
        self.sink
            .send(result)
            .inspect_err(|error| self.cancellation.cancel(error.clone()))
    }
}

pub type SubgraphBody = dyn Fn(&mut ExecutionContext, &mut dyn crate::EmissionSink) -> Result<FlowOutputs, WorkflowRunError>
    + Send
    + Sync
    + 'static;

/// Startup input metadata for one weakly connected Flow within a subgraph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubgraphFlowInputMetadata {
    /// Node IDs in the subgraph's canonical execution order.
    pub nodes: Vec<DefinitionId>,
    /// The subset of the subgraph's startup interface owned by this Flow.
    pub inputs: WorkflowInputSchema,
}

/// Startup inputs partitioned by the independent Flows in a subgraph.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubgraphInputMetadata {
    /// Independent Flows in canonical execution order.
    pub flows: Vec<SubgraphFlowInputMetadata>,
}

/// Compiler-frozen callable interface, independent of executor initialization.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubgraphInterface {
    pub outputs: Vec<PortSpec>,
    pub stream_outputs: Vec<PortSpec>,
    pub input_metadata: SubgraphInputMetadata,
}

impl SubgraphInputMetadata {
    /// Partitions a prepared Flow without changing its flat runtime input binding.
    pub fn from_flow(flow: &Flow) -> Self {
        Self::from_domains(
            flow.execution_domains(),
            flow.execution_order(),
            flow.nodes(),
            flow.input_schema(),
        )
    }

    pub fn from_domains<N>(
        layout: &crate::ExecutionDomains,
        order: &[crate::NodeId],
        nodes: &[crate::FlowNode<N>],
        schema: &WorkflowInputSchema,
    ) -> Self {
        let domains = layout.domains();
        let mut domain_flows = vec![usize::MAX; domains.len()];
        let mut components = Vec::<Vec<usize>>::new();
        for start in 0..domains.len() {
            if domain_flows[start] != usize::MAX {
                continue;
            }
            let component = components.len();
            components.push(Vec::new());
            let mut pending = vec![start];
            domain_flows[start] = component;
            while let Some(domain) = pending.pop() {
                components[component].push(domain);
                for adjacent in domains[domain]
                    .predecessors
                    .iter()
                    .chain(domains[domain].successors.iter())
                {
                    if domain_flows[*adjacent] == usize::MAX {
                        domain_flows[*adjacent] = component;
                        pending.push(*adjacent);
                    }
                }
            }
        }
        components.sort_by_key(|component| {
            component
                .iter()
                .map(|&domain| domains[domain].first_position)
                .min()
                .expect("a connected component contains a domain")
        });

        let mut node_flows = vec![usize::MAX; nodes.len()];
        for (component, domain_ids) in components.iter().enumerate() {
            for &domain in domain_ids {
                for node in domains[domain].nodes.iter() {
                    node_flows[node.index()] = component;
                }
            }
        }
        let flows = components
            .iter()
            .enumerate()
            .map(|(component, _)| {
                let nodes: Vec<_> = order
                    .iter()
                    .filter(|node| node_flows[node.index()] == component)
                    .map(|node| nodes[node.index()].definition_id.clone())
                    .collect();
                let mut inputs = WorkflowInputSchema::default();
                for node in &nodes {
                    if let Some(ports) = schema.inputs.get(node.as_str()) {
                        inputs.inputs.insert(node.to_string(), ports.clone());
                    }
                    if let Some(requirement) = schema.stdin.get(node.as_str()) {
                        inputs.stdin.insert(node.to_string(), requirement.clone());
                    }
                }
                SubgraphFlowInputMetadata { nodes, inputs }
            })
            .collect();
        Self { flows }
    }
}

#[derive(Clone)]
pub struct PreparedSubgraph {
    pub nodes: Vec<NodeIdentity>,
    /// Definition metadata can be completed after execution-mode resolution.
    pub origin: Option<SubgraphOrigin>,
    pub inputs: crate::WorkflowInputSchema,
    pub outputs: Vec<PortSpec>,
    pub stream_outputs: Vec<PortSpec>,
    /// Engine relationships supplied by a compiled graph's preparer.
    /// `None` denotes a manually prepared body without compiled graph facts.
    pub relations: Option<crate::GraphRelations>,
    /// The selected pass policy, independent of the receiver's opaque configuration.
    pub repeat: Option<Box<crate::RepeatDefinition>>,
    input_metadata: SubgraphInputMetadata,
    body: PreparedSubgraphBody,
}

/// A prepared body's definition identity, fixed or shared with its preparer
/// until execution-mode resolution finalizes the root workflow identity.
#[derive(Clone)]
pub enum SubgraphOrigin {
    Fixed(crate::FlowOrigin),
    Deferred {
        workflow_id: Arc<OnceLock<mf_telemetry::identity::WorkflowId>>,
        path: Vec<String>,
    },
}

#[derive(Clone)]
enum PreparedSubgraphBody {
    Flow(Flow),
    Scheduled(Arc<crate::callable_stream::CallableStream>),
    Finite(Arc<SubgraphBody>),
    Callback(crate::callback::HostCallback),
    Event(Arc<dyn Fn() -> Result<crate::PreparedStream, WorkflowRunError> + Send + Sync>),
}

/// A dynamic container that executes one prepared body with optional stream forwarding.
///
/// Prepare implementations through [`crate::PreparedNode::subgraph`]. The runtime
/// adapts the same execution method to terminal and streaming tasks and reflects
/// stream outputs from [`SubgraphNode::body`]. Scope creation, invocation count,
/// and result aggregation remain node-specific policies.
pub trait SubgraphNode: crate::NodePortContract + Send + Sync {
    fn body(&self) -> &PreparedSubgraph;

    fn supports_success_dependencies(&self) -> bool {
        true
    }

    fn execute(
        &self,
        inputs: crate::Inputs,
        context: &mut ExecutionContext,
        sink: &mut dyn crate::EmissionSink,
    ) -> Result<crate::NodeResult, crate::NodeExecutionError>;
}

pub(crate) struct SubgraphTask<N>(pub N);

impl<N: SubgraphNode> crate::NodePortContract for SubgraphTask<N> {
    fn ports(&self) -> crate::NodePorts {
        self.0.ports()
    }

    fn stream_outputs(&self) -> Vec<PortSpec> {
        self.0.body().stream_outputs.clone()
    }
}

impl<N: SubgraphNode> crate::TaskNode for SubgraphTask<N> {
    fn supports_success_dependencies(&self) -> bool {
        self.0.supports_success_dependencies()
    }

    fn execute(
        &self,
        inputs: crate::Inputs,
        context: &mut ExecutionContext,
    ) -> Result<crate::NodeResult, crate::NodeExecutionError> {
        self.0.execute(inputs, context, &mut crate::DiscardSink)
    }

    fn execute_with_sink(
        &self,
        inputs: crate::Inputs,
        context: &mut ExecutionContext,
        sink: &mut dyn crate::EmissionSink,
    ) -> Result<crate::NodeResult, crate::NodeExecutionError> {
        self.0.execute(inputs, context, sink)
    }
}

impl<N: SubgraphNode> crate::TaskStreamNode for SubgraphTask<N> {
    fn supports_success_dependencies(&self) -> bool {
        self.0.supports_success_dependencies()
    }

    fn execute(
        &self,
        inputs: crate::Inputs,
        context: &mut ExecutionContext,
        emitter: &mut crate::Emitter<'_>,
    ) -> Result<crate::NodeResult, crate::NodeExecutionError> {
        self.0.execute(inputs, context, emitter)
    }
}

impl PreparedSubgraph {
    /// Interface properties owned by this prepared body.
    ///
    /// Derivation reads only the prepared interface; it never executes the body
    /// or serializes its nodes.
    pub fn properties(&self) -> serde_json::Value {
        crate::interface_properties(&self.inputs, &self.outputs, &self.stream_outputs)
    }

    /// Retains an already compiled Flow and captures its execution interface metadata.
    pub fn from_flow(flow: Flow, nodes: Vec<NodeIdentity>) -> Self {
        let outputs = flow
            .plan()
            .outputs
            .iter()
            .map(|output| {
                let port = flow
                    .node_metadata(&output.node_id)
                    .expect("validated output node")
                    .ports
                    .outputs
                    .iter()
                    .find(|port| port.name == output.port)
                    .expect("validated output port");
                PortSpec::owned(
                    output.name.as_ref(),
                    port.value_type.clone(),
                    !output.optional,
                )
            })
            .collect();
        let input_metadata = SubgraphInputMetadata::from_flow(&flow);
        let stream_outputs = flow.stream_output_ports();
        Self::from_plan(
            flow,
            nodes,
            SubgraphInterface {
                outputs,
                stream_outputs,
                input_metadata,
            },
        )
    }

    /// Binds a compiler-validated interface without partitioning or inspecting the graph.
    pub fn from_plan(flow: Flow, nodes: Vec<NodeIdentity>, interface: SubgraphInterface) -> Self {
        Self {
            nodes,
            origin: None,
            inputs: flow.input_schema().clone(),
            outputs: interface.outputs,
            stream_outputs: interface.stream_outputs,
            relations: None,
            repeat: None,
            input_metadata: interface.input_metadata,
            body: PreparedSubgraphBody::Flow(flow),
        }
    }

    /// Binds ordinary stream dataflow in a callable scope. Domain-zero selections
    /// become terminal only after the entire invocation drains successfully.
    pub fn from_stream_plan(
        prepared: crate::PreparedStream,
        factories: crate::StreamOperatorFactories,
        nodes: Vec<NodeIdentity>,
        interface: SubgraphInterface,
    ) -> Result<Self, crate::NodeBuildError> {
        let inputs = prepared.plan().input_schema().clone();
        let body = crate::callable_stream::CallableStream::new(
            prepared,
            factories,
            &interface.stream_outputs,
        )?;
        Ok(Self {
            nodes,
            origin: None,
            inputs,
            outputs: interface.outputs,
            stream_outputs: interface.stream_outputs,
            relations: None,
            repeat: None,
            input_metadata: interface.input_metadata,
            body: PreparedSubgraphBody::Scheduled(Arc::new(body)),
        })
    }

    /// Returns the frozen scheduler layout, when this body has internal stream dataflow.
    pub fn scheduled_plan(&self) -> Option<&Arc<crate::StreamPlan>> {
        if let PreparedSubgraphBody::Scheduled(graph) = &self.body {
            Some(&graph.plan)
        } else {
            None
        }
    }

    /// Recovers a synchronous task Flow for injection into a typed node configuration.
    /// Host callbacks and Event factories have no equivalent finite Flow representation.
    pub fn into_flow(self) -> Result<Flow, crate::NodeBuildError> {
        match self.body {
            PreparedSubgraphBody::Flow(flow) => Ok(flow),
            PreparedSubgraphBody::Scheduled(_)
            | PreparedSubgraphBody::Finite(_)
            | PreparedSubgraphBody::Callback(_)
            | PreparedSubgraphBody::Event(_) => crate::NodeInvalidSubgraphSnafu {
                message: "prepared body is not backed by a compiled finite Flow",
            }
            .fail(),
        }
    }

    pub fn new(
        nodes: Vec<NodeIdentity>,
        outputs: Vec<PortSpec>,
        body: impl Fn(&mut ExecutionContext) -> Result<FlowOutputs, WorkflowRunError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self::streaming(nodes, outputs, Vec::new(), move |state, _| body(state))
    }

    pub fn streaming(
        nodes: Vec<NodeIdentity>,
        outputs: Vec<PortSpec>,
        stream_outputs: Vec<PortSpec>,
        body: impl Fn(
            &mut ExecutionContext,
            &mut dyn crate::EmissionSink,
        ) -> Result<FlowOutputs, WorkflowRunError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            nodes,
            origin: None,
            inputs: Default::default(),
            outputs,
            stream_outputs,
            relations: None,
            repeat: None,
            input_metadata: Default::default(),
            body: PreparedSubgraphBody::Finite(Arc::new(body)),
        }
    }

    /// Prepares a reusable Event Flow. The factory must instantiate fresh operator state.
    ///
    /// Selected outputs (including startup selections) are emissions. Event completion
    /// never manufactures terminal outputs. The legacy synchronous execution methods
    /// drain those emissions and return an empty map after successful completion.
    pub fn from_stream_factory(
        nodes: Vec<NodeIdentity>,
        inputs: WorkflowInputSchema,
        stream_outputs: Vec<PortSpec>,
        factory: impl Fn() -> Result<crate::PreparedStream, WorkflowRunError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            nodes,
            origin: None,
            inputs,
            outputs: Vec::new(),
            stream_outputs,
            relations: None,
            repeat: None,
            input_metadata: Default::default(),
            body: PreparedSubgraphBody::Event(Arc::new(factory)),
        }
    }

    pub fn is_event_stream(&self) -> bool {
        matches!(self.body, PreparedSubgraphBody::Event(_))
    }

    /// Starts an owned invocation without choosing the receiver's driving strategy.
    /// Synchronous execution methods keep finite bodies on the calling thread.
    pub fn start_in_context(
        &self,
        context: ExecutionContext,
    ) -> Result<crate::FlowInvocation, WorkflowRunError> {
        match &self.body {
            PreparedSubgraphBody::Flow(flow) => {
                let flow = flow.clone();
                crate::FlowInvocation::start_body(
                    Arc::new(move |state, sink| flow.execute_with_sink(state, sink)),
                    context,
                )
            }
            PreparedSubgraphBody::Scheduled(graph) => {
                let graph = graph.clone();
                crate::FlowInvocation::start_body(
                    Arc::new(move |state, sink| graph.execute(state, sink)),
                    context,
                )
            }
            PreparedSubgraphBody::Callback(_) => {
                let body = self.clone();
                crate::FlowInvocation::start_body(
                    Arc::new(move |state, sink| body.execute_with_sink(state, sink)),
                    context,
                )
            }
            PreparedSubgraphBody::Finite(body) => {
                crate::FlowInvocation::start_body(body.clone(), context)
            }
            PreparedSubgraphBody::Event(factory) => {
                let instance = factory()?.start_in_context(context);
                crate::flow_invocation::workflow_result(instance)
                    .map(crate::FlowInvocation::from_stream)
            }
        }
    }

    /// Records the body's canonical definition location for movable Flow handles.
    pub fn with_origin(mut self, origin: crate::FlowOrigin) -> Self {
        self.origin = Some(SubgraphOrigin::Fixed(origin));
        self
    }

    /// Shares a write-once root identity finalized after execution-mode resolution.
    ///
    /// Factories may capture and clone this body before the root graph's final
    /// identity is known. All clones resolve the same finalized identity without
    /// rebuilding executors or retaining provisional workflow IDs.
    pub fn with_origin_source(
        mut self,
        workflow_id: Arc<OnceLock<mf_telemetry::identity::WorkflowId>>,
        path: Vec<String>,
    ) -> Self {
        self.origin = Some(SubgraphOrigin::Deferred { workflow_id, path });
        self
    }

    /// Materializes the actual definition location, if its root identity is ready.
    pub fn origin(&self) -> Option<crate::FlowOrigin> {
        match self.origin.as_ref()? {
            SubgraphOrigin::Fixed(origin) => Some(origin.clone()),
            SubgraphOrigin::Deferred { workflow_id, path } => Some(crate::FlowOrigin {
                workflow_id: workflow_id.get()?.clone(),
                path: path.clone(),
            }),
        }
    }

    /// Records the actual engine relationships of the compiled body.
    pub fn with_relations(mut self, relations: crate::GraphRelations) -> Self {
        self.relations = Some(relations);
        self
    }

    /// Returns the compiled child edge key, or the owner ID for a manually prepared body.
    pub fn scope_key(&self, owner: &str, binding: &str) -> String {
        match &self.relations {
            None => owner.to_owned(),
            Some(relations) => relations
                .key
                .clone()
                .unwrap_or_else(|| crate::ScopePathEntry::binding_key(owner, binding)),
        }
    }

    /// Returns the frame input declared by the compiled body's relationships.
    pub fn scope_input(&self) -> Option<&crate::DefinitionId> {
        self.relations
            .as_ref()?
            .scope
            .as_ref()
            .map(|scope| &scope.input)
    }

    pub(super) fn with_callback(mut self, handler: crate::callback::HostCallback) -> Self {
        self.body = PreparedSubgraphBody::Callback(handler);
        self
    }

    /// Sets a manually supplied flat schema without inferring independent Flows.
    pub fn with_input_schema(mut self, inputs: crate::WorkflowInputSchema) -> Self {
        self.inputs = inputs;
        self.input_metadata = Default::default();
        self
    }

    /// Captures both the flat runtime schema and its independent-Flow metadata.
    pub fn with_flow_inputs(mut self, flow: &Flow) -> Self {
        self.inputs = flow.input_schema().clone();
        self.input_metadata = SubgraphInputMetadata::from_flow(flow);
        self
    }

    /// Sets matching flat and partitioned views captured before moving a Flow into the body.
    pub fn with_input_metadata(
        mut self,
        inputs: WorkflowInputSchema,
        input_metadata: SubgraphInputMetadata,
    ) -> Self {
        self.inputs = inputs;
        self.input_metadata = input_metadata;
        self
    }

    /// Returns input metadata available to both subgraph factories and executors.
    pub fn input_metadata(&self) -> &SubgraphInputMetadata {
        &self.input_metadata
    }

    pub fn execute_in_context(
        &self,
        state: &mut ExecutionContext,
    ) -> Result<FlowOutputs, WorkflowRunError> {
        self.execute_with_sink(state, &mut crate::DiscardSink)
    }

    /// Native callbacks need startup binding here; compiled finite and Event
    /// executors already own that work. Do not rebind inputs around those engines.
    pub fn invoke_with_sink(
        &self,
        state: &mut ExecutionContext,
        sink: &mut dyn crate::EmissionSink,
    ) -> Result<FlowOutputs, WorkflowRunError> {
        if matches!(self.body, PreparedSubgraphBody::Finite(_)) {
            state.bind_workflow_inputs(&self.inputs)?;
        }
        self.execute_with_sink(state, sink)
    }

    pub fn execute_with_sink(
        &self,
        state: &mut ExecutionContext,
        sink: &mut dyn crate::EmissionSink,
    ) -> Result<FlowOutputs, WorkflowRunError> {
        match &self.body {
            PreparedSubgraphBody::Flow(flow) => flow.execute_with_sink(state, sink),
            PreparedSubgraphBody::Scheduled(graph) => graph.execute(state, sink),
            PreparedSubgraphBody::Finite(body) => body(state, sink),
            PreparedSubgraphBody::Callback(handler) => {
                let args = crate::resolve_workflow_inputs(
                    &self.inputs,
                    state.workflow_arguments(),
                    |name| std::env::var_os(name),
                )?;
                let reply = handler.call(&args, &state.cancellation())?;
                reply.validate(&self.outputs)?;
                Ok(reply.delivered())
            }
            PreparedSubgraphBody::Event(_) => {
                let context = state.fork_domain_with_observation(state.observation().cloned());
                let invocation = self.start_in_context(context)?;
                while let Some(emission) = invocation.recv()? {
                    if let Err(error) = sink.send(emission.result) {
                        // Delivery belongs to the receiving execution, not merely
                        // this invocation's body/error-capture policy.
                        state.cancellation().cancel(error.clone());
                        return crate::flow_invocation::workflow_result(Err(error));
                    }
                }
                invocation.join()?;
                Ok(FlowOutputs::new())
            }
        }
    }
}

/// One frozen child emission selected by a containing scope.
#[derive(Clone, Debug)]
pub struct SubgraphStreamOutput {
    pub node: crate::NodeId,
    pub port: PortSpec,
    pub name: String,
    pub optional: bool,
}

pub(super) struct ProjectedSink<'a> {
    pub sink: &'a mut dyn crate::EmissionSink,
    pub outputs: &'a [SubgraphStreamOutput],
    pub node: crate::NodeId,
    pub definition_id: &'a crate::DefinitionId,
}

impl crate::EmissionSink for ProjectedSink<'_> {
    fn is_connected(&self) -> bool {
        self.sink.is_connected()
    }

    fn send(&mut self, result: crate::NodeResult) -> Result<(), crate::StreamError> {
        let mut projected = crate::NodeResult::default();
        for output in self.outputs {
            if output.node == self.node
                && let Some(value) = result.outputs.get(output.port.name.as_ref())
            {
                projected.outputs.insert(output.name.clone(), value.clone());
            } else {
                if output.node == self.node && !output.optional {
                    return Err(crate::NodeExecutionError::from(
                        crate::runner::InvalidOutputSnafu {
                            definition_id: self.definition_id.clone(),
                            message: format!(
                                "missing required exported stream output `{}`",
                                output.name
                            ),
                        }
                        .build(),
                    ))
                    .context(crate::stream_instance::ProducerSnafu {
                        definition_id: self.definition_id.clone(),
                    });
                }
                projected.skipped.insert(output.name.clone());
            }
        }
        self.sink.send(projected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EmissionSink, NodeId, NodeResult, ValueRef, ValueType};

    #[test]
    fn compiled_body_recovers_the_same_shared_flow_and_interface() {
        let flow = Flow::from_plan(
            Vec::new(),
            crate::FlowPlan {
                connections: Vec::new().into(),
                dependencies: Vec::new().into(),
                execution_order: Vec::new().into(),
                outputs: Vec::new().into(),
                execution_domains: crate::ExecutionDomains::from_parts(
                    Vec::new().into(),
                    Vec::new().into(),
                ),
            },
            WorkflowInputSchema::default(),
        );
        let prepared = PreparedSubgraph::from_flow(flow.clone(), Vec::new());
        assert!(prepared.relations.is_none());
        assert_eq!(&prepared.inputs, flow.input_schema());
        assert_eq!(
            prepared.input_metadata(),
            &SubgraphInputMetadata::from_flow(&flow)
        );
        assert!(!prepared.is_event_stream());
        let injected = prepared.into_flow().unwrap();
        assert!(std::ptr::eq(flow.plan(), injected.plan()));
    }

    #[test]
    fn callbacks_and_events_cannot_be_injected_as_compiled_flows() {
        let callback = PreparedSubgraph::new(Vec::new(), Vec::new(), |_| {
            panic!("conversion must not execute the callback")
        });
        let event = PreparedSubgraph::from_stream_factory(
            Vec::new(),
            WorkflowInputSchema::default(),
            Vec::new(),
            || panic!("conversion must not instantiate an Event flow"),
        );
        for prepared in [callback, event] {
            assert!(prepared.relations.is_none());
            assert!(matches!(
                prepared.into_flow(),
                Err(crate::NodeBuildError::InvalidSubgraph { message })
                    if message.contains("prepared body") && message.contains("compiled finite Flow")
            ));
        }
    }

    #[test]
    fn relations_builder_is_retained_by_clones_without_changing_the_original() {
        let original = PreparedSubgraph::streaming(Vec::new(), Vec::new(), Vec::new(), |_, _| {
            panic!("metadata changes must not execute the callback")
        });
        assert!(original.relations.is_none());
        assert!(original.scope_input().is_none());
        let relations = crate::GraphRelations {
            scope: Some(crate::ScopeRelations {
                input: "custom-input".into(),
                values: Default::default(),
                state_outputs: Default::default(),
                writes: Default::default(),
                exits: Default::default(),
            }),
            ..Default::default()
        };
        let prepared = original.clone().with_relations(relations.clone());
        assert_eq!(prepared.relations.as_ref(), Some(&relations));
        assert_eq!(prepared.scope_input().unwrap().as_str(), "custom-input");
        let cloned = prepared.clone();
        assert_eq!(cloned.relations, prepared.relations);
        assert!(original.relations.is_none());
        let callable = cloned.with_relations(crate::GraphRelations::default());
        assert!(callable.relations.is_some());
        assert!(callable.scope_input().is_none());
        assert_eq!(prepared.scope_input().unwrap().as_str(), "custom-input");
    }

    #[test]
    fn scope_keys_distinguish_manual_compiled_and_explicit_bindings() {
        let manual = PreparedSubgraph::new(Vec::new(), Vec::new(), |_| {
            panic!("reading scope keys must not execute the body")
        });
        assert_eq!(manual.scope_key("owner", "body"), "owner");
        let compiled = manual.with_relations(crate::GraphRelations::default());
        assert_eq!(
            compiled.scope_key("owner", "body"),
            crate::ScopePathEntry::binding_key("owner", "body")
        );
        let mapped_key = crate::ScopePathEntry::binding_key("mapped-owner", "selected");
        let mapped = compiled.with_relations(crate::GraphRelations {
            key: Some(mapped_key.clone()),
            ..Default::default()
        });
        assert_eq!(mapped.scope_key("owner", "body"), mapped_key);
    }

    #[test]
    fn projection_preserves_nested_sensitivity_and_marks_other_children_skipped() {
        struct Collect(Option<NodeResult>);
        impl EmissionSink for Collect {
            fn send(&mut self, result: NodeResult) -> Result<(), crate::StreamError> {
                self.0 = Some(result);
                Ok(())
            }
        }
        let payload = ValueRef::object([(
            "token".into(),
            ValueRef::from("private-value").into_secret(),
        )]);
        let outputs = vec![
            SubgraphStreamOutput {
                node: NodeId::new(0),
                port: PortSpec::new("value", ValueType::Object, true),
                name: "selected".into(),
                optional: false,
            },
            SubgraphStreamOutput {
                node: NodeId::new(1),
                port: PortSpec::new("value", ValueType::String, true),
                name: "other".into(),
                optional: false,
            },
        ];
        let mut collected = Collect(None);
        let mut sink = ProjectedSink {
            sink: &mut collected,
            outputs: &outputs,
            node: NodeId::new(0),
            definition_id: &"child".into(),
        };
        assert!(sink.is_connected());
        sink.send(crate::Outputs::from([("value".into(), payload.clone())]).into())
            .unwrap();
        let result = collected.0.unwrap();
        assert_eq!(result.outputs["selected"], payload);
        assert_eq!(
            serde_json::to_value(result.outputs["selected"].redacted()).unwrap(),
            serde_json::json!({"token":"[REDACTED]"})
        );
        assert!(!result.outputs.contains_key("other"));
        assert!(result.skipped.contains("other"));
    }
}
