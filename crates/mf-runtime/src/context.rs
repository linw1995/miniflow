use crate::ValueRef as Value;
use crate::node::LoopVariableTypeSnafu;
use crate::runner::{ContextSnafu, NodeExecutionSnafu};
use crate::worker::{ExecutionWorkers, RuntimeWorkerHandle};
use crate::{
    ContextValue, ExecutionOutputs, FlowNode, Inputs, NodeExecutionError, Outputs,
    WorkflowRunError, output_id,
};
use mf_telemetry::{
    event::{FailurePhase, LoopPathEntry, LoopSummary, SkipCause},
    observation::{BodyNodeObservation, BodyObservation, NodeObservation, RunObservation},
};
use snafu::{OptionExt, ResultExt, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicUsize, Ordering},
};

#[derive(Clone, Debug)]
pub struct ExecutionScope {
    node_id: String,
    source_id: String,
    variables: Outputs,
    types: BTreeMap<String, crate::ValueType>,
    index: usize,
    exit_requested: bool,
}

impl ExecutionScope {
    pub fn new(
        node_id: impl Into<String>,
        source_id: impl Into<String>,
        index: usize,
        variables: Outputs,
        types: BTreeMap<String, crate::ValueType>,
    ) -> Result<Self, NodeExecutionError> {
        ensure!(
            i64::try_from(index).is_ok(),
            crate::NodeExecutionFailedSnafu {
                message: "scope index exceeds the signed 64-bit range",
            }
        );
        Ok(Self {
            node_id: node_id.into(),
            source_id: source_id.into(),
            variables,
            types,
            index,
            exit_requested: false,
        })
    }
}

struct ScopeGuard<'a> {
    context: &'a mut ExecutionContext,
    parent_outputs: ExecutionOutputs,
    parent_exit_cutoff: Arc<AtomicUsize>,
    parent_node_state: BTreeMap<String, NodeState>,
    depth: usize,
}

impl Drop for ScopeGuard<'_> {
    fn drop(&mut self) {
        self.context.scopes.truncate(self.depth);
        self.context.outputs = std::mem::take(&mut self.parent_outputs);
        self.context.scope_exit_cutoff = self.parent_exit_cutoff.clone();
        self.context.pending_loop_write = None;
        self.context.node_state = std::mem::take(&mut self.parent_node_state);
        self.context.pending_node_write = None;
    }
}

#[derive(Clone, Debug, Default)]
struct NodeState {
    values: Outputs,
    writes: BTreeSet<String>,
}

#[derive(Clone, Debug)]
struct RootState {
    source_id: crate::DefinitionId,
    variables: Outputs,
    types: BTreeMap<String, crate::ValueType>,
}

struct RootStateGuard<'a> {
    context: &'a mut ExecutionContext,
    previous: Option<RootState>,
}

impl Drop for RootStateGuard<'_> {
    fn drop(&mut self) {
        self.context.root_state = self.previous.take();
        self.context.pending_root_write = None;
    }
}

struct NodeInvocationGuard<'a> {
    context: &'a mut ExecutionContext,
    previous: Option<crate::DefinitionId>,
}

impl Drop for NodeInvocationGuard<'_> {
    fn drop(&mut self) {
        self.context.current_node = self.previous.take();
    }
}

/// Dynamic task results retain the map-based execution contract.
pub type NodeResult = TypedNodeResult<Outputs>;

/// Output fields and execution control metadata returned by a typed task.
#[derive(Clone, Debug, Default)]
pub struct TypedNodeResult<O> {
    pub outputs: O,
    pub skipped: BTreeSet<String>,
    pub loop_summary: Option<LoopSummary>,
}

/// Dynamic publication or validated presence evidence for a generated internal result.
pub enum GeneratedNodeResult {
    Dynamic(NodeResult),
    Typed {
        produced: Vec<&'static str>,
        skipped: BTreeSet<String>,
        loop_summary: Option<LoopSummary>,
    },
}

impl GeneratedNodeResult {
    pub fn typed<O: crate::TypedNodeValue>(
        result: &TypedNodeResult<O>,
    ) -> Result<Self, NodeExecutionError> {
        let produced = result
            .outputs
            .validate_typed()
            .context(crate::node::OutputEncodeSnafu)?;
        Ok(Self::Typed {
            produced,
            skipped: result.skipped.clone(),
            loop_summary: result.loop_summary.clone(),
        })
    }

    pub fn encoded<O: crate::NodeOutputs>(
        result: TypedNodeResult<O>,
    ) -> Result<Self, NodeExecutionError> {
        Ok(Self::Dynamic(crate::encode_typed_result(result)?))
    }

    fn dynamic(&self) -> Option<&NodeResult> {
        match self {
            Self::Dynamic(result) => Some(result),
            Self::Typed { .. } => None,
        }
    }

    fn produced_names(&self) -> Vec<String> {
        let mut names: Vec<_> = match self {
            Self::Dynamic(result) => result.outputs.keys().cloned().collect(),
            Self::Typed { produced, .. } => {
                produced.iter().map(|name| (*name).to_owned()).collect()
            }
        };
        names.sort();
        names
    }

    fn skipped(&self) -> &BTreeSet<String> {
        match self {
            Self::Dynamic(result) => &result.skipped,
            Self::Typed { skipped, .. } => skipped,
        }
    }

    fn loop_summary(&self) -> Option<&LoopSummary> {
        match self {
            Self::Dynamic(result) => result.loop_summary.as_ref(),
            Self::Typed { loop_summary, .. } => loop_summary.as_ref(),
        }
    }
}

impl<O> From<O> for TypedNodeResult<O> {
    fn from(outputs: O) -> Self {
        Self {
            outputs,
            skipped: BTreeSet::new(),
            loop_summary: None,
        }
    }
}

/// State and shared services for one execution context.
#[derive(Debug)]
pub struct ExecutionContext {
    outputs: ExecutionOutputs,
    observation: Option<RunObservation>,
    body_observation: Option<BodyObservation>,
    scopes: Vec<ExecutionScope>,
    pending_loop_write: Option<(String, Value)>,
    root_state: Option<RootState>,
    pending_root_write: Option<(String, Value)>,
    node_state: BTreeMap<String, NodeState>,
    pending_node_write: Option<(String, String, Value)>,
    current_position: Option<usize>,
    current_node: Option<crate::DefinitionId>,
    scope_exit_cutoff: Arc<AtomicUsize>,
    snapshots: Option<crate::SnapshotRecorder>,
    scope_prefix: Vec<LoopPathEntry>,
    inputs: crate::ExecutionInputs,
    portals: BTreeMap<String, crate::ValueRef>,
    stdin: Option<std::sync::Arc<std::sync::Mutex<crate::TextInput>>>,
    cancellation: crate::StreamCancellation,
    worker_handle: Option<RuntimeWorkerHandle>,
    execution_workers: Weak<ExecutionWorkers>,
    worker_limit: NonZeroUsize,
    #[cfg(feature = "async")]
    future_executor: Arc<crate::future_execution::FutureExecutor>,
}

impl Default for ExecutionContext {
    fn default() -> Self {
        Self {
            outputs: ExecutionOutputs::default(),
            observation: None,
            body_observation: None,
            scopes: Vec::new(),
            pending_loop_write: None,
            root_state: None,
            pending_root_write: None,
            node_state: BTreeMap::new(),
            pending_node_write: None,
            current_position: None,
            current_node: None,
            scope_exit_cutoff: Arc::new(AtomicUsize::new(usize::MAX)),
            snapshots: None,
            scope_prefix: Vec::new(),
            inputs: crate::ExecutionInputs::default(),
            portals: BTreeMap::new(),
            stdin: None,
            cancellation: crate::StreamCancellation::default(),
            worker_handle: None,
            execution_workers: Weak::new(),
            worker_limit: crate::RuntimeOptions::default().max_parallel_domains,
            #[cfg(feature = "async")]
            future_executor: Arc::default(),
        }
    }
}

impl ExecutionContext {
    pub fn has_step_observation(&self) -> bool {
        self.observation.is_some() || self.body_observation.is_some()
    }

    pub fn begin_step_observation(&mut self, id: &str) -> Option<StepObservation> {
        let path = self.invocation_path();
        if let Some(run) = self.observation.as_mut() {
            if path.is_empty() {
                run.begin_node(id).map(StepObservation::Root)
            } else {
                run.begin_invocation(path, id).map(StepObservation::Root)
            }
        } else {
            self.body_observation
                .as_ref()
                .and_then(|body| body.begin_node(id))
                .map(StepObservation::Body)
        }
    }

    pub fn record_step_skipped(
        &mut self,
        id: &str,
        selected_inputs: Vec<mf_telemetry::event::InputSelection>,
        causes: Vec<SkipCause>,
        skipped_ports: Vec<String>,
    ) {
        let path = self.invocation_path();
        if let Some(run) = self.observation.as_mut() {
            if path.is_empty() {
                run.record_node_skipped(id, selected_inputs, causes, skipped_ports);
            } else {
                run.record_invocation_skipped(path, id, selected_inputs, causes, skipped_ports);
            }
        } else if let Some(body) = self.body_observation.as_ref() {
            body.record_node_skipped(id, selected_inputs, causes, skipped_ports);
        }
    }

    /// Identifies the executing node independently of optional observation.
    pub fn current_node(&self) -> Option<&str> {
        self.current_node.as_ref().map(crate::DefinitionId::as_str)
    }

    /// Checks an operation's limits between synchronous setup or conversion phases.
    #[cfg(feature = "async")]
    pub fn check_future_limits(
        &self,
        deadline: Option<std::time::Instant>,
    ) -> Result<(), crate::FutureExecutionError> {
        crate::future_execution::check_limits(&self.cancellation, deadline)
    }

    /// Drives an owned operation on the calling synchronous thread.
    /// Async hosts must invoke synchronous workflow APIs on a blocking thread.
    #[cfg(feature = "async")]
    pub fn execute_future<F: std::future::Future>(
        &self,
        future: F,
        deadline: Option<std::time::Instant>,
    ) -> Result<F::Output, crate::FutureExecutionError> {
        self.future_executor.execute(
            future,
            &self.cancellation,
            deadline,
            self.worker_limit.get(),
        )
    }

    pub fn set_stdin(&mut self, input: crate::TextInput) {
        self.stdin = Some(std::sync::Arc::new(std::sync::Mutex::new(input)));
    }

    pub fn set_cancellation(&mut self, cancellation: crate::StreamCancellation) {
        self.cancellation = cancellation;
    }
    pub fn cancellation(&self) -> crate::StreamCancellation {
        self.cancellation.clone()
    }

    pub fn stdin_line(&self) -> Result<Option<String>, crate::StreamError> {
        let input = self.stdin.as_ref().ok_or_else(|| {
            crate::stream_instance::ExecutionSnafu {
                message: "stdin is unavailable".to_owned(),
            }
            .build()
        })?;
        input.lock().unwrap().next_line(&self.cancellation)
    }

    pub fn fork_stream(&self, observation: Option<RunObservation>) -> Self {
        Self {
            outputs: self.outputs.clone(),
            stdin: self.stdin.clone(),
            cancellation: self.cancellation.clone(),
            observation,
            body_observation: None,
            scopes: Vec::new(),
            pending_loop_write: None,
            root_state: None,
            pending_root_write: None,
            node_state: BTreeMap::new(),
            pending_node_write: None,
            current_position: None,
            current_node: None,
            scope_exit_cutoff: self.scope_exit_cutoff.clone(),
            snapshots: self.snapshots.clone(),
            scope_prefix: self.scope_prefix.clone(),
            inputs: crate::ExecutionInputs::default(),
            portals: self.portals.clone(),
            worker_handle: self.worker_handle.clone(),
            execution_workers: self.execution_workers.clone(),
            worker_limit: self.worker_limit,
            #[cfg(feature = "async")]
            future_executor: self.future_executor.clone(),
        }
    }

    /// Attaches invocation services to a freshly initialized message frame without
    /// replacing its published values or message-specific input bindings.
    pub fn inherit_invocation(&mut self, source: &Self) {
        self.observation = source.observation.clone();
        self.body_observation = source.body_observation.clone();
        self.scopes = source.scopes.clone();
        self.root_state = source.root_state.clone();
        self.node_state = source.node_state.clone();
        self.scope_prefix = source.scope_prefix.clone();
        self.scope_exit_cutoff = source.scope_exit_cutoff.clone();
        self.portals = source.portals.clone();
        self.snapshots = source.snapshots.clone();
        self.stdin = source.stdin.clone();
        self.cancellation = source.cancellation.clone();
        self.worker_handle = source.worker_handle.clone();
        self.execution_workers = source.execution_workers.clone();
        self.worker_limit = source.worker_limit;
        #[cfg(feature = "async")]
        {
            self.future_executor = source.future_executor.clone();
        }
    }

    pub fn set_workflow_arguments(&mut self, arguments: crate::WorkflowArguments) {
        self.inputs.set_arguments(arguments);
    }

    /// Installs call-scoped portal values for this invocation and its descendants.
    ///
    /// Portal values are read-only. A nested call replaces the whole map instead of
    /// merging it, so a child cannot observe a partially shadowed ancestor.
    pub fn set_portals(&mut self, portals: BTreeMap<String, crate::ValueRef>) {
        self.portals = portals;
    }

    /// Populates declared upstream context references (and skipped markers) for a remote Actor call.
    pub fn set_actor_references(&mut self, values: Outputs, skipped: BTreeSet<String>) {
        let mut portals = BTreeMap::new();
        for (key, value) in &values {
            if let Some(portal_name) = key.strip_prefix("%portal.") {
                portals.insert(portal_name.to_owned(), value.clone());
            }
        }
        self.portals = portals;
        let mut outputs = ExecutionOutputs::from_values(values);
        for key in skipped {
            outputs.set_skipped(key);
        }
        self.outputs = outputs;
    }

    /// Borrows the portal values supplied by the host or the nearest ancestor call.
    pub fn portals(&self) -> &BTreeMap<String, crate::ValueRef> {
        &self.portals
    }

    /// Borrows the explicit startup arguments of the current Flow call.
    pub fn workflow_arguments(&self) -> &crate::WorkflowArguments {
        self.inputs.arguments()
    }

    pub(super) fn initialize_target(
        &mut self,
        target: &crate::NodeTarget,
        inputs: crate::WorkflowArguments,
        context: crate::WorkflowArguments,
    ) -> Result<(), WorkflowRunError> {
        snafu::ensure!(
            self.scopes.is_empty(),
            ContextSnafu {
                definition_id: target.id.as_str(),
                message: "isolated execution requires a top-level context",
            }
        );
        target.validate_context(&context)?;
        self.set_workflow_arguments(inputs);
        self.bind_workflow_inputs(&target.inputs)?;
        if self.inputs.stdin_owner().is_none() {
            self.stdin = None;
        }
        self.outputs = ExecutionOutputs::from_values(context.0);
        self.current_position = None;
        self.pending_loop_write = None;
        self.root_state = None;
        self.pending_root_write = None;
        self.node_state.clear();
        self.pending_node_write = None;
        self.scope_exit_cutoff = Arc::new(AtomicUsize::new(usize::MAX));
        Ok(())
    }

    pub(super) fn target_outputs<N>(
        &mut self,
        node: &FlowNode<N>,
    ) -> Result<Outputs, WorkflowRunError> {
        let mut outputs = Outputs::new();
        let id = node.definition_id.as_str();
        for (port, key) in node.metadata.ports.outputs.iter().zip(node.output_keys()) {
            if !port.required && !self.outputs.contains_output(key) {
                continue;
            }
            if let Some(value) = self.select_output_keyed(&port.name, id, key, !port.required)? {
                outputs.insert(port.name.to_string(), value);
            }
        }
        Ok(outputs)
    }

    pub fn bind_workflow_inputs(
        &mut self,
        schema: &crate::WorkflowInputSchema,
    ) -> Result<(), WorkflowRunError> {
        self.inputs
            .bind(schema, |name| std::env::var_os(name), self.stdin.is_some())?;
        Ok(())
    }

    pub(super) fn set_frame_observation(&mut self, observation: RunObservation) {
        self.observation = Some(observation);
    }

    pub fn configure_worker_limit(&mut self, limit: NonZeroUsize) {
        self.worker_limit = limit;
    }

    pub fn worker_limit(&self) -> NonZeroUsize {
        self.worker_limit
    }

    pub fn set_worker_handle(&mut self, handle: RuntimeWorkerHandle) {
        self.worker_handle = Some(handle);
    }

    pub fn worker_handle(&self) -> Option<RuntimeWorkerHandle> {
        self.worker_handle
            .as_ref()
            .filter(|handle| handle.worker_count() > 0 && handle.is_active())
            .cloned()
            .or_else(|| self.execution_workers.upgrade()?.handle())
    }

    pub fn existing_worker_scope(&self) -> Option<Arc<ExecutionWorkers>> {
        self.execution_workers.upgrade()
    }

    /// Keeps this execution's lazy worker pool alive across related contexts.
    /// Hold the returned owner until all work in those contexts has completed.
    pub fn worker_scope(&mut self) -> Arc<ExecutionWorkers> {
        if let Some(workers) = self.execution_workers.upgrade() {
            return workers;
        }
        let workers = Arc::new(ExecutionWorkers::new(self.worker_limit.get()));
        self.execution_workers = Arc::downgrade(&workers);
        workers
    }

    /// Reuses active workers or initializes the pool owned by `worker_scope`.
    ///
    /// # Panics
    /// Panics if no active worker handle or live worker scope is available.
    pub fn initialize_workers(&self) -> Result<RuntimeWorkerHandle, crate::WorkerPoolError> {
        if let Some(handle) = self.worker_handle() {
            return Ok(handle);
        }
        self.execution_workers
            .upgrade()
            .expect("parallel execution owns a worker scope")
            .initialize()
    }

    /// Runs independent synchronous jobs through the active runtime worker pool.
    ///
    /// The builder receives a context sharing the execution's lazy worker scope.
    /// Direct node invocations own a temporary scope. `max_jobs` bounds the number
    /// of jobs prepared by the builder; zero skips the builder entirely.
    pub fn run_parallel<T, F>(
        &mut self,
        max_jobs: usize,
        build_jobs: impl FnOnce(&Self) -> Vec<F>,
    ) -> Result<Vec<T>, crate::WorkerPoolError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        if max_jobs == 0 {
            return Ok(Vec::new());
        }
        let _workers = self.worker_scope();
        let jobs = build_jobs(self);
        if jobs.len() <= 1 || self.worker_limit.get() == 1 {
            let results: Vec<_> = jobs
                .into_iter()
                .map(|job| std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)))
                .collect();
            return Ok(results
                .into_iter()
                .map(|result| match result {
                    Ok(value) => value,
                    Err(payload) => std::panic::resume_unwind(payload),
                })
                .collect());
        }
        Ok(self.initialize_workers()?.run_parallel(jobs))
    }

    /// Runs up to `max_workers` cooperative pull-loop workers bounded by this execution's
    /// shared worker pool without blocking on pool saturation.
    pub fn run_parallel_cooperative<F>(
        &mut self,
        max_workers: usize,
        build_worker: impl Fn(&Self) -> F,
    ) -> Result<(), crate::WorkerPoolError>
    where
        F: FnOnce() + Send + 'static,
    {
        let worker_count = max_workers.min(self.worker_limit.get());
        if worker_count == 0 {
            return Ok(());
        }
        let _workers = self.worker_scope();
        if worker_count == 1 || self.worker_limit.get() == 1 {
            build_worker(self)();
            return Ok(());
        }
        self.initialize_workers()?
            .run_cooperative(worker_count, || build_worker(self));
        Ok(())
    }

    pub fn replace_execution_position(&mut self, position: Option<usize>) -> Option<usize> {
        std::mem::replace(&mut self.current_position, position)
    }

    pub fn scope_exit_cutoff(&self) -> usize {
        self.scope_exit_cutoff.load(Ordering::Acquire)
    }

    pub fn for_message<N>(
        source: &FlowNode<N>,
        result: NodeResult,
    ) -> Result<Self, WorkflowRunError> {
        let mut context = Self::default();
        context.publish(source, Some(result))?;
        Ok(context)
    }

    pub fn fork_domain_snapshot(
        &self,
        observation: Option<RunObservation>,
        visibility: crate::OutputVisibility,
    ) -> Self {
        self.fork_domain(observation, self.outputs.fork_snapshot(Some(visibility)))
    }

    pub fn fork_domain_with_observation(&self, observation: Option<RunObservation>) -> Self {
        self.fork_domain(observation, self.outputs.fork_snapshot(None))
    }

    fn fork_domain(&self, observation: Option<RunObservation>, outputs: ExecutionOutputs) -> Self {
        Self {
            outputs,
            observation,
            body_observation: self.body_observation.clone(),
            scopes: self.scopes.clone(),
            pending_loop_write: None,
            root_state: self.root_state.clone(),
            pending_root_write: None,
            node_state: self
                .node_state
                .iter()
                .map(|(id, state)| {
                    (
                        id.clone(),
                        NodeState {
                            values: state.values.clone(),
                            writes: BTreeSet::new(),
                        },
                    )
                })
                .collect(),
            pending_node_write: None,
            current_position: None,
            current_node: None,
            scope_exit_cutoff: self.scope_exit_cutoff.clone(),
            snapshots: self.snapshots.clone(),
            scope_prefix: self.scope_prefix.clone(),
            inputs: self.inputs.clone(),
            portals: self.portals.clone(),
            stdin: self.stdin.clone(),
            cancellation: self.cancellation.clone(),
            worker_handle: self.worker_handle.clone(),
            execution_workers: self.execution_workers.clone(),
            worker_limit: self.worker_limit,
            #[cfg(feature = "async")]
            future_executor: self.future_executor.clone(),
        }
    }

    pub fn merge_domain_outputs<'a, N: 'a>(
        &mut self,
        source: &Self,
        nodes: impl IntoIterator<Item = &'a FlowNode<N>>,
    ) {
        self.outputs.merge_nodes(&source.outputs, nodes);
        for (id, state) in &source.node_state {
            let fresh = !self.node_state.contains_key(id);
            let target = self.node_state.entry(id.clone()).or_default();
            for (name, value) in &state.values {
                if fresh || state.writes.contains(name) {
                    target.values.insert(name.clone(), value.clone());
                    self.outputs.set_value(output_id(id, name), value.clone());
                }
            }
            target.writes.extend(state.writes.iter().cloned());
        }
        if let (Some(target), Some(source)) = (&mut self.root_state, &source.root_state) {
            for (name, value) in &source.variables {
                if !target
                    .variables
                    .get(name)
                    .is_some_and(|previous| previous.ptr_eq(value))
                {
                    target.variables.insert(name.clone(), value.clone());
                    self.outputs
                        .set_value(output_id(target.source_id.as_str(), name), value.clone());
                }
            }
        }
        for (scope_index, scope) in source.scopes.iter().enumerate() {
            if let Some(target) = self.scopes.get_mut(scope_index) {
                for (name, value) in &scope.variables {
                    // JSON equality ignores secret metadata; preserve metadata-only writes.
                    if !target
                        .variables
                        .get(name)
                        .is_some_and(|previous| previous.ptr_eq(value))
                    {
                        target.variables.insert(name.clone(), value.clone());
                        self.outputs
                            .set_value(output_id(&target.source_id, name), value.clone());
                    }
                }
                target.exit_requested |= scope.exit_requested;
            }
        }
    }

    pub fn event_inputs<N>(
        &mut self,
        node: &FlowNode<N>,
        dependencies: &[crate::FlowDependency],
    ) -> Result<Option<Inputs>, WorkflowRunError> {
        let (inputs, resolution) = self.event_input_resolution(node, dependencies)?;
        Ok(resolution.causes.is_empty().then_some(inputs))
    }

    pub fn event_input_resolution<N>(
        &mut self,
        node: &FlowNode<N>,
        dependencies: &[crate::FlowDependency],
    ) -> Result<(Inputs, crate::InputResolution), WorkflowRunError> {
        let mut inputs = Inputs::new();
        let resolution = self.inputs.resolve_node_inputs(
            node,
            !self.scopes.is_empty(),
            dependencies.iter().map(crate::FlowDependency::borrowed),
            |dependency| self.output(dependency.source_key.as_ref()).map(Some),
            &mut inputs,
        )?;
        Ok((inputs, resolution))
    }

    pub fn resolve_event_inputs<N>(
        &mut self,
        _node: &FlowNode<N>,
        resolve: impl FnOnce(&Self, &mut Inputs) -> Result<crate::InputResolution, WorkflowRunError>,
    ) -> Result<(Inputs, crate::InputResolution), WorkflowRunError> {
        let mut inputs = Inputs::new();
        let resolution = resolve(self, &mut inputs)?;
        Ok((inputs, resolution))
    }

    pub fn set_snapshot_recorder(&mut self, recorder: crate::SnapshotRecorder) {
        self.snapshots = Some(recorder);
    }

    pub fn execute_task_stream<N>(
        &mut self,
        node: &FlowNode<N>,
        executor: &crate::TaskStreamExecutor,
        inputs: Inputs,
        sink: &mut dyn crate::EmissionSink,
    ) -> Result<Option<LoopSummary>, crate::NodeExecutionError> {
        let snapshot_inputs = self.snapshots.as_ref().map(|_| inputs.clone());
        self.capture_node(node, &inputs, None, crate::SnapshotOutcome::Started, None);
        let result = self.with_node(node.definition_id.clone(), |context| {
            executor.execute_with_sink(inputs, context, sink)
        });
        let result = result.and_then(|result| {
            let snapshot = self.snapshots.as_ref().map(|_| result.clone());
            let summary = result.loop_summary.clone();
            self.publish(node, Some(result))?;
            if let Some(inputs) = &snapshot_inputs {
                self.capture_node(
                    node,
                    inputs,
                    snapshot.as_ref(),
                    crate::SnapshotOutcome::Succeeded,
                    None,
                );
            }
            Ok(summary)
        });
        if let Err(error) = &result
            && let Some(inputs) = &snapshot_inputs
        {
            self.capture_node(
                node,
                inputs,
                None,
                crate::SnapshotOutcome::Failed,
                Some(error),
            );
        }
        result
    }

    pub fn with_node<T, E>(
        &mut self,
        node: crate::DefinitionId,
        invoke: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        let previous = self.current_node.replace(node);
        let guard = NodeInvocationGuard {
            context: self,
            previous,
        };
        invoke(guard.context)
    }

    pub fn snapshot_recorder(&self) -> Option<&crate::SnapshotRecorder> {
        self.snapshots.as_ref()
    }

    pub fn body_observation(&self) -> Option<&BodyObservation> {
        self.body_observation.as_ref()
    }

    pub fn fork_body(&self, observation: Option<BodyObservation>) -> Self {
        let mut child = Self::for_body(observation);
        child.cancellation = self.cancellation.clone();
        child.worker_handle = self.worker_handle.clone();
        child.execution_workers = self.execution_workers.clone();
        child.worker_limit = self.worker_limit;
        #[cfg(feature = "async")]
        {
            child.future_executor = self.future_executor.clone();
        }
        child.snapshots = self.snapshots.clone();
        child.scope_prefix = self.invocation_path();
        child.portals = self.portals.clone();
        child
    }

    fn override_portals(&mut self, portals: &BTreeMap<String, crate::ValueRef>) {
        self.portals.extend(
            portals
                .iter()
                .map(|(name, value)| (name.clone(), value.clone())),
        );
    }

    /// Isolates a call's values and loop control while charging work to the caller's budget.
    pub fn run_call<T>(
        &mut self,
        id: &str,
        arguments: crate::WorkflowArguments,
        nodes: &[crate::NodeIdentity],
        run: impl FnOnce(&mut Self) -> Result<T, WorkflowRunError>,
    ) -> Result<T, WorkflowRunError> {
        self.run_call_with_portals(id, arguments, &BTreeMap::new(), nodes, run)
    }

    /// Isolates a call's values and loop control while overlaying scoped portal bindings
    /// for the child invocation and its descendants.
    pub fn run_call_with_portals<T>(
        &mut self,
        id: &str,
        arguments: crate::WorkflowArguments,
        portals: &BTreeMap<String, crate::ValueRef>,
        nodes: &[crate::NodeIdentity],
        run: impl FnOnce(&mut Self) -> Result<T, WorkflowRunError>,
    ) -> Result<T, WorkflowRunError> {
        snafu::ensure!(
            !id.trim().is_empty() && self.invocation_path().len() < mf_telemetry::MAX_SCOPE_DEPTH,
            ContextSnafu {
                definition_id: id,
                message: "invalid or excessively nested Flow call scope"
            }
        );
        let mut path = self.invocation_path();
        path.push(LoopPathEntry::Call { call_id: id.into() });
        let mut call = if let Some(observation) = self.observation.as_mut() {
            observation.begin_call(id, path.clone(), None)
        } else {
            self.body_observation
                .as_ref()
                .map(|observation| observation.begin_call(id, None))
        };
        let _call_guard = call
            .as_ref()
            .map(mf_telemetry::observation::CallObservation::enter);
        let body_observation = self
            .body_observation
            .as_ref()
            .map(|observation| observation.for_call_node(id, nodes));
        let mut child = self.fork_body(body_observation);
        child.observation = self.observation.clone();
        child.scope_prefix = path;
        child.set_workflow_arguments(arguments);
        child.override_portals(portals);
        let result = run(&mut child);
        if let Some(call) = &mut call {
            call.finish(result.is_err());
        }
        result
    }

    /// Invokes an edge-carried Flow at its actual definition location.
    ///
    /// Anonymous native bodies can execute without observation. An observed call
    /// must resolve its origin in the current description before any body effects;
    /// the invoker is never treated as the body's static definition owner.
    pub fn run_flow<T>(
        &mut self,
        id: &str,
        arguments: crate::WorkflowArguments,
        origin: Option<&crate::FlowOrigin>,
        nodes: &[crate::NodeIdentity],
        run: impl FnOnce(&mut Self) -> Result<T, WorkflowRunError>,
    ) -> Result<T, WorkflowRunError> {
        self.run_flow_with_portals(id, arguments, &BTreeMap::new(), origin, nodes, run)
    }

    /// Invokes an edge-carried Flow with scoped portal bindings overlaid on top of
    /// the caller's portals.
    pub fn run_flow_with_portals<T>(
        &mut self,
        id: &str,
        arguments: crate::WorkflowArguments,
        portals: &BTreeMap<String, crate::ValueRef>,
        origin: Option<&crate::FlowOrigin>,
        nodes: &[crate::NodeIdentity],
        run: impl FnOnce(&mut Self) -> Result<T, WorkflowRunError>,
    ) -> Result<T, WorkflowRunError> {
        let parent_path = self.invocation_path();
        ensure!(
            !id.trim().is_empty() && parent_path.len() < mf_telemetry::MAX_SCOPE_DEPTH,
            ContextSnafu {
                definition_id: id,
                message: "invalid or excessively nested Flow invocation scope",
            }
        );
        ensure!(
            origin.is_some()
                || (self.observation.is_none()
                    && self.body_observation.is_none()
                    && self.snapshots.is_none()),
            ContextSnafu {
                definition_id: id,
                message: "observed Flow invocation requires a known definition origin",
            }
        );
        if let (Some(observation), Some(origin)) = (&self.observation, origin) {
            observation
                .validate_flow_origin(id, &parent_path, origin)
                .boxed()
                .context(crate::NodePluginFailedSnafu)
                .context(NodeExecutionSnafu { definition_id: id })?;
        }
        let mut body_observation = self
            .body_observation
            .as_ref()
            .zip(origin)
            .map(|(observation, origin)| observation.for_flow_node(id, origin, nodes))
            .transpose()
            .boxed()
            .context(crate::NodePluginFailedSnafu)
            .context(NodeExecutionSnafu { definition_id: id })?;
        let mut path = parent_path;
        path.push(match origin {
            Some(origin) => LoopPathEntry::Flow {
                call_id: id.into(),
                definition: origin.clone(),
            },
            // This frame records runtime ancestry only. No observed definition
            // lookup is allowed for an anonymous native body (checked above).
            None => LoopPathEntry::Call { call_id: id.into() },
        });
        let mut call = if let Some(observation) = self.observation.as_mut() {
            observation.begin_call(id, path.clone(), origin)
        } else {
            self.body_observation
                .as_ref()
                .map(|observation| observation.begin_call(id, origin))
        };
        let _call_guard = call
            .as_ref()
            .map(mf_telemetry::observation::CallObservation::enter);
        if let Some(observation) = &mut body_observation {
            observation.rebind_context();
        }
        let mut child = self.fork_body(body_observation);
        child.observation = self.observation.clone();
        child.scope_prefix = path;
        child.set_workflow_arguments(arguments);
        child.override_portals(portals);
        let result = (|| {
            crate::flow_invocation::workflow_result(
                child.cancellation().failure().map_or(Ok(()), Err),
            )?;
            let result = run(&mut child)?;
            crate::flow_invocation::workflow_result(
                child.cancellation().failure().map_or(Ok(()), Err),
            )?;
            Ok(result)
        })();
        if let Some(call) = &mut call {
            call.finish(result.is_err());
        }
        result
    }

    /// Invokes an independently observed executor. Only the calling node belongs
    /// to this artifact; no child definition or snapshot scope is fabricated.
    pub fn run_external_flow<T>(
        &mut self,
        id: &str,
        arguments: crate::WorkflowArguments,
        run: impl FnOnce(&mut Self) -> Result<T, WorkflowRunError>,
    ) -> Result<T, WorkflowRunError> {
        self.run_external_flow_with_portals(id, arguments, &BTreeMap::new(), run)
    }

    /// Invokes an independently observed executor with scoped portal bindings.
    pub fn run_external_flow_with_portals<T>(
        &mut self,
        id: &str,
        arguments: crate::WorkflowArguments,
        portals: &BTreeMap<String, crate::ValueRef>,
        run: impl FnOnce(&mut Self) -> Result<T, WorkflowRunError>,
    ) -> Result<T, WorkflowRunError> {
        let mut child = self.fork_body(None);
        child.snapshots = None;
        child.run_flow_with_portals(id, arguments, portals, None, &[], run)
    }

    /// Includes enclosing body scopes even when observation and snapshots are disabled.
    pub fn invocation_path(&self) -> Vec<LoopPathEntry> {
        let mut path = self.scope_prefix.clone();
        path.extend(self.scope_path());
        path
    }

    fn capture_node<N>(
        &self,
        node: &FlowNode<N>,
        inputs: &Inputs,
        result: Option<&NodeResult>,
        outcome: crate::SnapshotOutcome,
        error: Option<&dyn std::fmt::Display>,
    ) {
        if let Some(recorder) = &self.snapshots {
            recorder.record(crate::SnapshotEvent {
                scope: self.invocation_path(),
                node: node.definition_id.as_str().into(),
                snapshot: crate::NodeSnapshot {
                    inputs: crate::snapshot::ports_snapshot(inputs),
                    outputs: result.map_or_else(
                        || crate::ValueRef::object([]),
                        |result| crate::snapshot::ports_snapshot(&result.outputs),
                    ),
                    skipped: if outcome == crate::SnapshotOutcome::Skipped {
                        node.metadata
                            .ports
                            .outputs
                            .iter()
                            .map(|port| port.name.to_string())
                            .collect::<Vec<_>>()
                            .into()
                    } else {
                        result
                            .map_or_else(Vec::new, |result| {
                                result.skipped.iter().cloned().collect()
                            })
                            .into()
                    },
                    outcome,
                    error: error.map(|error| error.to_string().into()),
                },
            });
        }
    }

    pub fn for_body(body_observation: Option<BodyObservation>) -> Self {
        Self {
            body_observation,
            ..Self::default()
        }
    }

    pub fn observation(&self) -> Option<&RunObservation> {
        self.observation.as_ref()
    }

    pub fn observation_mut(&mut self) -> Option<&mut RunObservation> {
        self.observation.as_mut()
    }

    pub fn scope_path(&self) -> Vec<LoopPathEntry> {
        self.scopes
            .iter()
            .map(|scope| LoopPathEntry::Loop {
                loop_id: scope.node_id.clone(),
                index: mf_telemetry::Count::try_from(scope.index as i64)
                    .expect("scope index is bounded"),
            })
            .collect()
    }

    /// Runs a synchronous execution scope without changing its result or installing providers.
    pub fn run<T, E: std::fmt::Display>(
        observation: Option<RunObservation>,
        execute: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut state = Self {
            observation,
            ..Self::default()
        };
        let _context = state.observation.as_ref().map(RunObservation::enter);
        let result = execute(&mut state);
        if let Some(run) = state.observation.as_mut() {
            run.finish(
                result
                    .as_ref()
                    .err()
                    .map(|error| error as &dyn std::fmt::Display),
            );
        }
        result
    }

    pub fn preparation_failed_in_loop(
        &mut self,
        scope: &[&str],
        id: &str,
        error: &dyn std::fmt::Display,
    ) {
        if let Some(run) = self.observation.as_mut() {
            run.preparation_failed_unattributed(format!(
                "Loop scope {} node `{id}`: {error}",
                serde_json::to_string(scope).expect("scope IDs serialize")
            ));
        }
    }

    pub fn preparation_failed(&mut self, id: &str, error: &dyn std::fmt::Display) {
        if let Some(run) = self.observation.as_mut() {
            run.preparation_failed(id, error.to_string());
        }
    }

    pub fn select_observation_failure(&mut self, error: &WorkflowRunError) {
        let Some(observation) = self.observation.as_mut() else {
            return;
        };
        let (node, phase) = match error {
            WorkflowRunError::Dependency { definition_id, .. }
            | WorkflowRunError::SuccessDependency { definition_id, .. } => {
                (Some(definition_id.to_string()), FailurePhase::Dependency)
            }
            WorkflowRunError::InputType { definition_id, .. } => {
                (Some(definition_id.to_string()), FailurePhase::Dependency)
            }
            WorkflowRunError::OutputType { definition_id, .. }
            | WorkflowRunError::InvalidOutput { definition_id, .. } => {
                (Some(definition_id.to_string()), FailurePhase::Publication)
            }
            WorkflowRunError::OutputSelection { .. } => (None, FailurePhase::OutputSelection),
            WorkflowRunError::NodeExecution { definition_id, .. } => {
                (Some(definition_id.to_string()), FailurePhase::Execution)
            }
            WorkflowRunError::Context { definition_id, .. } => {
                (Some(definition_id.to_string()), FailurePhase::Execution)
            }
            WorkflowRunError::WorkflowInputs { .. } => (None, FailurePhase::Dependency),
            WorkflowRunError::NodeTarget { .. } => (None, FailurePhase::Dependency),
            WorkflowRunError::WorkerPool { .. } | WorkflowRunError::HostCallback { .. } => {
                (None, FailurePhase::Execution)
            }
        };
        observation.select_failure(node, phase, error.to_string());
    }

    pub fn select_output(
        &mut self,
        name: &str,
        node: &str,
        port: &str,
        optional: bool,
    ) -> Result<Option<Value>, WorkflowRunError> {
        let key = output_id(node, port);
        self.select_output_keyed(name, node, &key, optional)
    }

    /// Selects through a precomputed `output_id` key, with the same instrumentation.
    pub fn select_output_keyed(
        &mut self,
        name: &str,
        node: &str,
        key: &str,
        optional: bool,
    ) -> Result<Option<Value>, WorkflowRunError> {
        let result = self.outputs.select_output_key(name, node, key, optional);
        if let (Err(error), Some(run)) = (&result, self.observation.as_mut()) {
            run.output_selection_failed(error.to_string());
        }
        result
    }

    /// Reads availability without decoding a transferred typed value.
    pub fn output_available(&self, node: &str, port: &str) -> Result<bool, NodeExecutionError> {
        self.outputs.output_available(node, port)
    }

    /// Reads availability through a precomputed `output_id` key.
    pub fn output_available_key(&self, key: &str) -> Result<bool, NodeExecutionError> {
        self.outputs.output_available_key(key)
    }

    pub fn resolve_node_inputs<'a, N>(
        &self,
        node: &FlowNode<N>,
        dependencies: impl IntoIterator<Item = ExecutionDependency<'a>>,
        transferred_inputs: &[&str],
        inputs: &mut Inputs,
        causes: BTreeSet<SkipCause>,
    ) -> Result<crate::InputResolution, WorkflowRunError> {
        self.inputs.resolve_node_inputs_with_causes(
            node,
            !self.scopes.is_empty(),
            dependencies,
            |dependency| {
                let key = dependency.source_key.as_ref();
                if dependency
                    .input
                    .is_some_and(|input| transferred_inputs.contains(&input))
                    && self.outputs.is_transferred(key)
                {
                    return Ok(None);
                }
                self.output(key).map(Some)
            },
            inputs,
            causes,
        )
    }

    pub fn output(&self, id: &str) -> Result<ContextValue<'_>, NodeExecutionError> {
        self.outputs.output(id)
    }

    /// Establish invocation-local state without adding a container or hiding startup arguments.
    pub fn run_root_scope<T>(
        &mut self,
        scope: &crate::RootScopeRelations,
        run: impl FnOnce(&mut Self) -> Result<T, WorkflowRunError>,
    ) -> Result<T, WorkflowRunError> {
        scope
            .validate_values()
            .context(crate::node::WorkflowVariablesSnafu)
            .context(NodeExecutionSnafu {
                definition_id: scope.input.clone(),
            })?;
        let previous = self.root_state.replace(RootState {
            source_id: scope.input.clone(),
            variables: scope
                .initial
                .iter()
                .map(|(name, value)| (name.clone(), Value::from(value.clone())))
                .collect(),
            types: scope.values.clone(),
        });
        let guard = RootStateGuard {
            context: self,
            previous,
        };
        run(guard.context)
    }

    pub(crate) fn root_values(&self) -> Result<Outputs, NodeExecutionError> {
        self.root_state
            .as_ref()
            .map(|state| state.variables.clone())
            .context(crate::NodeExecutionFailedSnafu {
                message: "variables source is outside a Flow state scope",
            })
    }

    pub(crate) fn stage_root_write(
        &mut self,
        variable: &str,
        value: Value,
    ) -> Result<(), NodeExecutionError> {
        let state = self
            .root_state
            .as_ref()
            .context(crate::NodeExecutionFailedSnafu {
                message: "assignment is outside a Flow state scope",
            })?;
        let value_type =
            state
                .types
                .get(variable)
                .with_context(|| crate::NodeExecutionFailedSnafu {
                    message: format!("unknown workflow variable `{variable}`"),
                })?;
        value_type
            .validate_shared(&value)
            .context(crate::node::WorkflowVariableTypeSnafu { variable })?;
        self.pending_root_write = Some((variable.to_owned(), value));
        Ok(())
    }

    pub(crate) fn scope_values(&self) -> Result<Outputs, NodeExecutionError> {
        let frame = self
            .scopes
            .last()
            .with_context(|| crate::NodeExecutionFailedSnafu {
                message: "scope source is outside an execution scope",
            })?;
        let mut values = frame.variables.clone();
        values.insert("index".into(), Value::from(frame.index as i64));
        Ok(values)
    }

    pub(crate) fn request_scope_exit(&mut self) -> Result<(), NodeExecutionError> {
        let frame = self
            .scopes
            .last_mut()
            .with_context(|| crate::NodeExecutionFailedSnafu {
                message: "scope exit is outside an execution scope",
            })?;
        frame.exit_requested = true;
        if let Some(position) = self.current_position {
            self.scope_exit_cutoff.fetch_min(position, Ordering::AcqRel);
        }
        Ok(())
    }

    pub fn scope_exit_requested(&self) -> bool {
        self.scopes.last().is_some_and(|frame| frame.exit_requested)
    }

    pub(crate) fn stage_scope_write(
        &mut self,
        variable: &str,
        value: Value,
    ) -> Result<(), NodeExecutionError> {
        let frame = self
            .scopes
            .last()
            .with_context(|| crate::NodeExecutionFailedSnafu {
                message: "Loop assignment is outside a Loop frame",
            })?;
        let value_type =
            frame
                .types
                .get(variable)
                .with_context(|| crate::NodeExecutionFailedSnafu {
                    message: format!("unknown Loop variable `{variable}`"),
                })?;
        value_type
            .validate_shared(&value)
            .context(LoopVariableTypeSnafu { variable })?;
        self.pending_loop_write = Some((variable.to_owned(), value));
        Ok(())
    }

    /// Initializes state owned by a synthetic node source in this invocation.
    pub fn node_state(&mut self, source: &str, initial: Outputs) -> Outputs {
        self.node_state
            .entry(source.into())
            .or_insert_with(|| NodeState {
                values: initial,
                writes: BTreeSet::new(),
            })
            .values
            .clone()
    }

    /// Stages a provider-validated state update until its instruction succeeds.
    pub fn stage_node_write(
        &mut self,
        source: &str,
        field: &str,
        value: Value,
    ) -> Result<(), NodeExecutionError> {
        ensure!(
            self.node_state
                .get(source)
                .is_some_and(|state| state.values.contains_key(field)),
            crate::NodeExecutionFailedSnafu {
                message: format!("unknown node state `{source}.{field}`"),
            }
        );
        self.pending_node_write = Some((source.into(), field.into(), value));
        Ok(())
    }

    /// Executes one Loop pass inside its scope and closes its observation even on unwind.
    pub fn run_loop_pass<T>(
        &mut self,
        scope: ExecutionScope,
        run: impl FnOnce(&mut Self) -> Result<T, WorkflowRunError>,
    ) -> Result<(T, Outputs, bool), WorkflowRunError> {
        self.run_loop_pass_with_nodes(scope, &[], run)
    }

    /// Executes one Loop pass inside its scope, retaining item-body observation ancestry when
    /// running inside an iteration item.
    pub fn run_loop_pass_with_nodes<T>(
        &mut self,
        scope: ExecutionScope,
        nodes: &[crate::NodeIdentity],
        run: impl FnOnce(&mut Self) -> Result<T, WorkflowRunError>,
    ) -> Result<(T, Outputs, bool), WorkflowRunError> {
        use mf_telemetry::event::LoopPassOutcome;
        let scope_key = scope.node_id.clone();
        let pass_index = scope.index;
        self.run_scope(scope, |state| {
            let path = state.invocation_path();
            let mut pass = if let Some(observation) = state.observation_mut() {
                let pass = observation.begin_loop_pass(path.clone());
                if pass.is_none() && observation.supports_loops() {
                    observation.loop_pass_started(path.clone());
                }
                pass
            } else {
                state
                    .body_observation
                    .as_ref()
                    .map(|obs| obs.begin_loop_pass(&scope_key, pass_index))
            };
            let _guard = pass.as_ref().map(|pass| pass.enter());
            let previous_body = state
                .body_observation
                .as_ref()
                .map(|obs| obs.for_loop_pass(&scope_key, pass_index, nodes))
                .map(|nested| state.body_observation.replace(nested));
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(state)));
            if let Some(previous) = previous_body {
                state.body_observation = previous;
            }
            let outcome = if !matches!(&result, Ok(Ok(_))) {
                LoopPassOutcome::Failed
            } else if state.scope_exit_requested() {
                LoopPassOutcome::Exit
            } else {
                LoopPassOutcome::Completed
            };
            if let Some(pass) = &mut pass {
                pass.finish(outcome);
            } else if let Some(observation) = state.observation_mut().filter(|o| o.supports_loops())
            {
                observation.loop_pass_finished(path, outcome);
            }
            result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    }

    pub fn run_scope<T>(
        &mut self,
        scope: ExecutionScope,
        run: impl FnOnce(&mut Self) -> Result<T, WorkflowRunError>,
    ) -> Result<(T, Outputs, bool), WorkflowRunError> {
        let depth = self.scopes.len();
        let parent_outputs = std::mem::take(&mut self.outputs);
        let parent_exit_cutoff = std::mem::replace(
            &mut self.scope_exit_cutoff,
            Arc::new(AtomicUsize::new(usize::MAX)),
        );
        self.scopes.push(scope);
        let parent_node_state = std::mem::take(&mut self.node_state);
        let guard = ScopeGuard {
            context: self,
            parent_outputs,
            parent_exit_cutoff,
            parent_node_state,
            depth,
        };
        let state = &mut *guard.context;
        let result = run(state);
        let frame = state.scopes.pop().expect("execution scope was just pushed");
        result.map(|output| (output, frame.variables, frame.exit_requested))
    }

    fn commit_pending_writes(&mut self) {
        if let Some((source, field, value)) = self.pending_node_write.take() {
            let state = self
                .node_state
                .get_mut(&source)
                .expect("validated node state");
            state.values.insert(field.clone(), value.clone());
            state.writes.insert(field.clone());
            self.outputs.set_value(output_id(&source, &field), value);
        }
        if let Some((variable, value)) = self.pending_root_write.take() {
            let state = self
                .root_state
                .as_mut()
                .expect("validated root write has state");
            state.variables.insert(variable.clone(), value.clone());
            self.outputs
                .set_value(output_id(state.source_id.as_str(), &variable), value);
        }
        if let Some((variable, value)) = self.pending_loop_write.take() {
            let frame = self
                .scopes
                .last_mut()
                .expect("validated Loop write has a frame");
            frame.variables.insert(variable.clone(), value.clone());
            // Later body steps read the current state through the synthetic source.
            self.outputs
                .set_value(output_id(&frame.source_id, &variable), value);
        }
    }

    fn publish_generated<N>(
        &mut self,
        node: &FlowNode<N>,
        result: Option<GeneratedNodeResult>,
    ) -> Result<(), WorkflowRunError> {
        self.outputs
            .publish_generated(node, result)
            .inspect_err(|_| {
                self.pending_loop_write = None;
                self.pending_root_write = None;
                self.pending_node_write = None;
            })?;
        self.commit_pending_writes();
        Ok(())
    }

    fn publish<N>(
        &mut self,
        node: &FlowNode<N>,
        result: Option<NodeResult>,
    ) -> Result<(), WorkflowRunError> {
        self.outputs.publish(node, result).inspect_err(|_| {
            self.pending_loop_write = None;
            self.pending_root_write = None;
            self.pending_node_write = None;
        })?;
        self.commit_pending_writes();
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExecutionDependency<'a> {
    /// Candidates with the same target input form one exclusive group.
    pub exclusive: bool,
    pub input: Option<&'a str>,
    pub source_node: &'a str,
    pub source_output: &'a str,
    /// Precomputed `output_id` of the source node port.
    pub source_key: std::borrow::Cow<'a, str>,
}

pub enum StepObservation {
    Root(NodeObservation),
    Body(BodyNodeObservation),
}

impl StepObservation {
    pub fn enter(&self) -> opentelemetry::ContextGuard {
        match self {
            Self::Root(step) => step.enter(),
            Self::Body(step) => step.enter(),
        }
    }

    pub fn set_input_selections(&mut self, selected: Vec<mf_telemetry::event::InputSelection>) {
        match self {
            Self::Root(step) => step.set_input_selections(selected),
            Self::Body(step) => step.set_input_selections(selected),
        }
    }
    pub fn started(&mut self, ctx: &mut ExecutionContext) {
        match self {
            Self::Root(step) => ctx.observation.as_mut().unwrap().node_started(step),
            Self::Body(step) => step.started(),
        }
    }

    pub fn failed(self, ctx: &mut ExecutionContext, phase: FailurePhase, message: String) {
        match self {
            Self::Root(step) => ctx
                .observation
                .as_mut()
                .unwrap()
                .node_failed(step, phase, message),
            Self::Body(step) => step.failed(phase, message),
        }
    }

    pub fn succeeded(
        self,
        ctx: &mut ExecutionContext,
        produced_ports: Vec<String>,
        skipped_ports: Vec<String>,
        loop_summary: Option<LoopSummary>,
    ) {
        match self {
            Self::Root(step) => ctx
                .observation
                .as_mut()
                .unwrap()
                .node_succeeded_with_loop_summary(
                    step,
                    produced_ports,
                    skipped_ports,
                    loop_summary,
                ),
            Self::Body(step) => step.succeeded(produced_ports, skipped_ports),
        }
    }

    pub fn skipped(
        self,
        ctx: &mut ExecutionContext,
        causes: Vec<SkipCause>,
        skipped_ports: Vec<String>,
    ) {
        match self {
            Self::Root(step) => {
                ctx.observation
                    .as_mut()
                    .unwrap()
                    .node_skipped(step, causes, skipped_ports)
            }
            Self::Body(step) => step.skipped(causes, skipped_ports),
        }
    }
}

/// Executes one step of a validated plan, in its topological order.
pub fn execute_node_in_context(
    node: &crate::TaskFlowNode,
    dependencies: &[ExecutionDependency<'_>],
    ctx: &mut ExecutionContext,
) -> Result<(), WorkflowRunError> {
    let dependencies = if dependencies.is_sorted() {
        std::borrow::Cow::Borrowed(dependencies)
    } else {
        let mut ordered = dependencies.to_vec();
        ordered.sort();
        std::borrow::Cow::Owned(ordered)
    };
    execute_ordered_task_in_context(node, node.node.as_ref(), dependencies.iter().cloned(), ctx)
}

pub(super) fn execute_ordered_task_in_context<'a, N>(
    node: &FlowNode<N>,
    task: &dyn crate::TaskNode,
    dependencies: impl IntoIterator<Item = ExecutionDependency<'a>>,
    ctx: &mut ExecutionContext,
) -> Result<(), WorkflowRunError> {
    execute_generated_node_in_context(node, dependencies, ctx, &[], |inputs, ctx| {
        task.execute(inputs, ctx).map(GeneratedNodeResult::Dynamic)
    })
}

/// Invokes a generated task through the ordinary dependency and observation lifecycle.
pub fn execute_generated_node_in_context<'a, N>(
    node: &FlowNode<N>,
    dependencies: impl IntoIterator<Item = ExecutionDependency<'a>>,
    ctx: &mut ExecutionContext,
    transferred_inputs: &[&str],
    invoke: impl FnOnce(
        Inputs,
        &mut ExecutionContext,
    ) -> Result<GeneratedNodeResult, NodeExecutionError>,
) -> Result<(), WorkflowRunError> {
    execute_resolved_node_in_context(
        node,
        ctx,
        |ctx, inputs| {
            ctx.resolve_node_inputs(
                node,
                dependencies,
                transferred_inputs,
                inputs,
                BTreeSet::new(),
            )
        },
        invoke,
    )
}

/// Runs prepared input resolution through the shared observation and publication lifecycle.
pub fn execute_resolved_node_in_context<N>(
    node: &FlowNode<N>,
    ctx: &mut ExecutionContext,
    resolve: impl FnOnce(
        &ExecutionContext,
        &mut Inputs,
    ) -> Result<crate::InputResolution, WorkflowRunError>,
    invoke: impl FnOnce(
        Inputs,
        &mut ExecutionContext,
    ) -> Result<GeneratedNodeResult, NodeExecutionError>,
) -> Result<(), WorkflowRunError> {
    let id = node.definition_id.as_str();
    ctx.pending_loop_write = None;
    ctx.pending_root_write = None;
    ctx.pending_node_write = None;
    let mut inputs = Inputs::new();
    let resolution = match resolve(ctx, &mut inputs) {
        Ok(resolution) => resolution,
        Err(error) => {
            let step = ctx.begin_step_observation(id);
            let _step_context = step.as_ref().map(StepObservation::enter);
            if let Some(step) = step {
                step.failed(ctx, FailurePhase::Dependency, error.to_string());
            }
            ctx.capture_node(
                node,
                &inputs,
                None,
                crate::SnapshotOutcome::Failed,
                Some(&error),
            );
            return Err(error);
        }
    };
    if !resolution.causes.is_empty() {
        let snapshot_inputs = ctx.snapshots.as_ref().map(|_| inputs.clone());
        let mut skipped_ports = Vec::new();
        if ctx.has_step_observation() {
            skipped_ports.extend(
                node.metadata
                    .ports
                    .outputs
                    .iter()
                    .map(|port| port.name.to_string()),
            );
            skipped_ports.sort();
        }
        ctx.publish_generated(node, None)?;
        if let Some(inputs) = &snapshot_inputs {
            ctx.capture_node(node, inputs, None, crate::SnapshotOutcome::Skipped, None);
        }
        ctx.record_step_skipped(
            id,
            resolution.selected,
            resolution.causes.into_iter().collect(),
            skipped_ports,
        );
        return Ok(());
    }
    let mut step = ctx.begin_step_observation(id);
    let _step_context = step.as_ref().map(StepObservation::enter);
    if let Some(step) = step.as_mut() {
        step.set_input_selections(resolution.selected);
    }
    let snapshot_inputs = ctx.snapshots.as_ref().map(|_| inputs.clone());
    ctx.capture_node(node, &inputs, None, crate::SnapshotOutcome::Started, None);
    if let Some(step) = step.as_mut() {
        step.started(ctx);
    }
    let result = {
        let previous = ctx.current_node.replace(node.definition_id.clone());
        let guard = NodeInvocationGuard {
            context: ctx,
            previous,
        };
        invoke(inputs, guard.context).with_context(|_| NodeExecutionSnafu {
            definition_id: node.definition_id.clone(),
        })
    };
    let result = match result {
        Ok(result) => result,
        Err(error) => {
            if let Some(step) = step.take() {
                step.failed(ctx, FailurePhase::Execution, error.to_string());
            }
            if let Some(inputs) = &snapshot_inputs {
                ctx.capture_node(
                    node,
                    inputs,
                    None,
                    crate::SnapshotOutcome::Failed,
                    Some(&error),
                );
            }
            return Err(error);
        }
    };
    let mut produced_ports = Vec::new();
    let mut skipped_ports = Vec::new();
    if step.is_some() {
        produced_ports.extend(result.produced_names());
        skipped_ports.extend(result.skipped().iter().cloned());
    }
    let loop_summary = result.loop_summary().cloned();
    let snapshot_result = ctx
        .snapshots
        .as_ref()
        .and_then(|_| result.dynamic().cloned());
    let result = ctx.publish_generated(node, Some(result));
    if let Some(inputs) = &snapshot_inputs {
        let outcome = if result.is_err() {
            crate::SnapshotOutcome::Failed
        } else {
            crate::SnapshotOutcome::Succeeded
        };
        ctx.capture_node(
            node,
            inputs,
            snapshot_result.as_ref(),
            outcome,
            result
                .as_ref()
                .err()
                .map(|error| error as &dyn std::fmt::Display),
        );
    }
    if let Some(step) = step.take() {
        match &result {
            Err(error) => step.failed(ctx, FailurePhase::Publication, error.to_string()),
            Ok(()) => step.succeeded(ctx, produced_ports, skipped_ports, loop_summary),
        }
    }
    result
}

/// Reads a selection without instrumentation; observed executors use `ExecutionContext::select_output`.
pub fn select_context_output(
    ctx: &ExecutionContext,
    name: &str,
    node: &str,
    port: &str,
    optional: bool,
) -> Result<Option<Value>, WorkflowRunError> {
    ctx.outputs.select_output(name, node, port, optional)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Flow, NodePorts, PortSpec, TaskNode, ValueType};
    use serde_json::json;
    use std::error::Error;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct EmitNode(Outputs);

    #[test]
    fn unrelated_domains_cannot_revert_committed_node_state() {
        let mut context = ExecutionContext::default();
        context.node_state(
            "%choose",
            Outputs::from([("enables".into(), json!(["first"]).into())]),
        );
        let unrelated = context.fork_domain_with_observation(None);
        let mut writer = context.fork_domain_with_observation(None);
        writer
            .stage_node_write("%choose", "enables", json!(["second"]).into())
            .unwrap();
        writer.commit_pending_writes();
        let nodes: Vec<FlowNode> = Vec::new();
        context.merge_domain_outputs(&writer, &nodes);
        context.merge_domain_outputs(&unrelated, &nodes);
        assert_eq!(
            context.node_state("%choose", Outputs::new())["enables"],
            json!(["second"])
        );
        assert!(
            matches!(context.output("%choose.enables").unwrap(), ContextValue::Value(value) if *value == json!(["second"]))
        );
    }

    #[test]
    fn node_state_scopes_restore_after_failure_and_calls_are_isolated() {
        let mut context = ExecutionContext::default();
        let initial = Outputs::from([("enables".into(), json!(["first"]).into())]);
        context.node_state("%choose", initial.clone());
        let scope =
            ExecutionScope::new("repeat", "%loop", 0, Outputs::new(), BTreeMap::new()).unwrap();
        assert!(
            context
                .run_scope(scope, |state| {
                    assert!(state.node_state.is_empty());
                    state.node_state("%choose", Outputs::new());
                    crate::runner::ContextSnafu {
                        definition_id: "child",
                        message: "failed",
                    }
                    .fail::<()>()
                })
                .is_err()
        );
        assert_eq!(context.node_state("%choose", Outputs::new()), initial);
        context
            .run_call("call", Default::default(), &[], |state| {
                assert!(state.node_state.is_empty());
                Ok(())
            })
            .unwrap();
        assert!(
            context
                .stage_node_write("%missing", "enables", json!([]).into())
                .is_err()
        );
    }

    #[test]
    fn call_failure_and_unwinding_preserve_parent_state_and_charge_shared_resources() {
        let mut context = ExecutionContext::default();
        assert!(
            context
                .run_call(" ", Default::default(), &[], |_| Ok(()))
                .is_err()
        );
        context.scope_prefix = vec![
            LoopPathEntry::Call {
                call_id: "parent".into()
            };
            mf_telemetry::MAX_SCOPE_DEPTH
        ];
        assert!(
            context
                .run_call("child", Default::default(), &[], |_| Ok(()))
                .is_err()
        );
        context.scope_prefix.clear();
        context
            .outputs
            .set_value("parent.value".into(), json!(1).into());
        context.current_node = Some("caller".into());
        let workers = context.worker_scope();
        for unwinds in [false, true] {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                context.run_call(
                    "child",
                    Default::default(),
                    &[],
                    |child| -> Result<(), WorkflowRunError> {
                        assert!(child.output("parent.value").is_err());
                        assert_eq!(child.current_node(), None);
                        assert!(Arc::ptr_eq(&workers, &child.worker_scope()));
                        child
                            .outputs
                            .set_value("parent.value".into(), json!(2).into());
                        if unwinds {
                            panic!("call unwound");
                        }
                        Err(WorkflowRunError::NodeExecution {
                            definition_id: "work".into(),
                            source: Box::<dyn Error + Send + Sync>::from(std::io::Error::other(
                                "call failed",
                            ))
                            .into(),
                        })
                    },
                )
            }));
            if unwinds {
                assert!(result.is_err());
            } else {
                assert!(result.unwrap().is_err());
            }
            assert_eq!(
                context
                    .select_output("value", "parent", "value", false)
                    .unwrap()
                    .unwrap(),
                json!(1)
            );
            assert_eq!(context.current_node(), Some("caller"));
            assert!(context.invocation_path().is_empty());
        }
    }

    #[test]
    fn concurrent_flow_invocations_share_workers_and_limits_without_values() {
        let mut context = ExecutionContext::default();
        context.configure_worker_limit(NonZeroUsize::new(2).unwrap());
        context.outputs.set_value("ambient.value".into(), 99.into());
        context.set_workflow_arguments(crate::WorkflowArguments(Inputs::from([(
            "ambient.argument".into(),
            99.into(),
        )])));
        let workers = context.worker_scope();
        let expected_workers = workers.clone();
        let effects = Arc::new(AtomicUsize::new(0));
        let executions = effects.clone();
        let concurrent = Arc::new(std::sync::Barrier::new(2));
        let flow = crate::FlowValue::new(crate::PreparedSubgraph::new(
            Vec::new(),
            Vec::new(),
            move |child| {
                assert!(child.output("ambient.value").is_err());
                assert!(child.workflow_arguments().0.is_empty());
                assert!(child.scope_path().is_empty());
                assert_eq!(child.worker_limit().get(), 2);
                assert!(Arc::ptr_eq(&expected_workers, &child.worker_scope()));
                concurrent.wait();
                executions.fetch_add(1, Ordering::SeqCst);
                Ok(Default::default())
            },
        ))
        .unwrap();
        let results = context
            .run_parallel(2, |parent| {
                (0..2)
                    .map(|index| {
                        let mut caller = parent.fork_domain_with_observation(None);
                        let flow = flow.clone();
                        move || {
                            flow.invoke(&format!("invoke-{index}"), Default::default(), &mut caller)
                        }
                    })
                    .collect()
            })
            .unwrap();
        assert!(results.iter().all(Result::is_ok));
        assert_eq!(effects.load(Ordering::SeqCst), 2);
        assert_eq!(
            context.output("ambient.value").unwrap(),
            ContextValue::Value(&99.into())
        );
        assert!(
            context
                .workflow_arguments()
                .0
                .contains_key("ambient.argument")
        );
        assert!(context.invocation_path().is_empty());
    }

    #[test]
    fn flow_invocations_check_cancellation_before_body_effects_and_after_completion() {
        for cancelled_before in [false, true] {
            let mut context = ExecutionContext::default();
            let effects = Arc::new(AtomicUsize::new(0));
            let executions = effects.clone();
            let flow = crate::FlowValue::new(crate::PreparedSubgraph::new(
                Vec::new(),
                Vec::new(),
                move |child| {
                    executions.fetch_add(1, Ordering::SeqCst);
                    child.cancellation().cancel(
                        crate::StreamExecutionSnafu {
                            message: "cancelled inside Flow",
                        }
                        .build(),
                    );
                    Ok(Default::default())
                },
            ))
            .unwrap();
            if cancelled_before {
                context.cancellation().cancel(
                    crate::StreamExecutionSnafu {
                        message: "cancelled before Flow",
                    }
                    .build(),
                );
            }
            assert!(
                flow.invoke("invoke", Default::default(), &mut context)
                    .is_err()
            );
            assert_eq!(
                effects.load(Ordering::SeqCst),
                usize::from(!cancelled_before)
            );
            assert!(context.cancellation().failure().is_some());
            assert!(context.invocation_path().is_empty());
        }
    }

    #[test]
    fn observed_flow_invocations_require_a_known_same_artifact_origin_before_effects() {
        use mf_telemetry::{
            description::{
                LoopBodyDescription, NodeDescription, WorkflowDescription,
                WorkflowDescriptionVersion,
            },
            identity::{RunId, WorkflowId},
            observation::Observer,
        };
        let workflow_id = WorkflowId::from_definition(&json!({"workflow":"current"}), &[]).unwrap();
        let path = vec![crate::ScopePathEntry::binding_key("producer", "body")];
        let description = WorkflowDescription {
            version: WorkflowDescriptionVersion::V2026_11_09,
            workflow_id: workflow_id.clone(),
            execution: Some(mf_telemetry::description::ExecutionDescription {
                mode: mf_telemetry::description::ExecutionMode::Single,
            }),
            nodes: vec![
                NodeDescription {
                    id: "producer".into(),
                    kind: "builtin.constant".into(),
                },
                NodeDescription {
                    id: "invoke".into(),
                    kind: "workflow.call".into(),
                },
            ],
            data_edges: Vec::new(),
            control_edges: Vec::new(),
            order_edges: Vec::new(),
            execution_order: vec!["producer".into(), "invoke".into()],
            loop_bodies: vec![LoopBodyDescription {
                path: path.clone(),
                source: None,
                state_outputs: BTreeMap::new(),
                nodes: Vec::new(),
                data_edges: Vec::new(),
                control_edges: Vec::new(),
                order_edges: Vec::new(),
                execution_order: Vec::new(),
                clusters: Vec::new(),
            }],
            clusters: Vec::new(),
        };
        let valid_origin = crate::FlowOrigin { workflow_id, path };
        let foreign = crate::FlowOrigin {
            workflow_id: WorkflowId::from_definition(&json!({"workflow":"foreign"}), &[]).unwrap(),
            path: valid_origin.path.clone(),
        };
        let unknown = crate::FlowOrigin {
            workflow_id: valid_origin.workflow_id.clone(),
            path: vec![crate::ScopePathEntry::binding_key("missing", "body")],
        };
        for origin in [
            None,
            Some(foreign),
            Some(unknown),
            Some(valid_origin.clone()),
        ] {
            let valid = origin.as_ref() == Some(&valid_origin);
            let effects = Arc::new(AtomicUsize::new(0));
            let executions = effects.clone();
            let expected = valid_origin.clone();
            let mut body = crate::PreparedSubgraph::new(Vec::new(), Vec::new(), move |child| {
                executions.fetch_add(1, Ordering::SeqCst);
                assert_eq!(
                    child.invocation_path(),
                    [LoopPathEntry::Flow {
                        call_id: "invoke".into(),
                        definition: expected.clone(),
                    }]
                );
                Ok(Default::default())
            });
            if let Some(origin) = origin {
                body = body.with_origin(origin);
            }
            let flow = crate::FlowValue::new(body).unwrap();
            let observation = Observer::stderr(0)
                .start_with_description(description.clone(), RunId::new())
                .unwrap();
            let result = ExecutionContext::run(Some(observation), |context| {
                flow.invoke("invoke", Default::default(), context)
            });
            assert_eq!(result.is_ok(), valid);
            assert_eq!(effects.load(Ordering::SeqCst), usize::from(valid));
        }

        // Snapshot-only observation also needs a real definition origin; anonymous
        // Call ancestry would otherwise claim a child that does not exist.
        let flow =
            crate::FlowValue::new(crate::PreparedSubgraph::new(Vec::new(), Vec::new(), |_| {
                panic!("anonymous observed body must not execute")
            }))
            .unwrap();
        let mut context = ExecutionContext::default();
        context.set_snapshot_recorder(crate::SnapshotRecorder::new(|_| {
            panic!("rejected invocation must not publish fabricated snapshots")
        }));
        let error = flow
            .invoke("invoke", Default::default(), &mut context)
            .unwrap_err();
        assert!(
            error.to_string().contains("known definition origin"),
            "{error}"
        );
    }

    #[test]
    fn flow_scope_validation_and_unwinding_preserve_the_parent_frame() {
        let mut context = ExecutionContext::default();
        assert!(
            context
                .run_flow(" ", Default::default(), None, &[], |_| Ok(()))
                .is_err()
        );
        context.scope_prefix = vec![
            LoopPathEntry::Call {
                call_id: "enclosing".into(),
            };
            mf_telemetry::MAX_SCOPE_DEPTH
        ];
        assert!(
            context
                .run_flow("invoke", Default::default(), None, &[], |_| Ok(()))
                .is_err()
        );
        context.scope_prefix.clear();
        context.outputs.set_value("parent.value".into(), 1.into());
        context.current_node = Some("invoke".into());
        let scope = ExecutionScope::new(
            "enclosing-loop",
            "%frame",
            0,
            Outputs::from([("value".into(), 2.into())]),
            BTreeMap::from([("value".into(), ValueType::Int64)]),
        )
        .unwrap();
        context
            .run_scope(scope, |parent| {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    parent.run_flow(
                        "invoke",
                        Default::default(),
                        None,
                        &[],
                        |child| -> Result<(), WorkflowRunError> {
                            assert!(child.scope_path().is_empty());
                            assert!(child.scope_values().is_err());
                            assert!(child.output("parent.value").is_err());
                            assert!(child.current_node().is_none());
                            assert!(child.stdin.is_none());
                            panic!("unwound Flow body");
                        },
                    )
                }));
                assert!(result.is_err());
                assert_eq!(parent.current_node(), Some("invoke"));
                assert_eq!(parent.scope_values().unwrap()["value"], json!(2));
                assert!(!parent.scope_exit_requested());
                Ok(())
            })
            .unwrap();
        assert_eq!(
            context.output("parent.value").unwrap(),
            ContextValue::Value(&1.into())
        );
        assert!(context.invocation_path().is_empty());
    }

    #[test]
    fn worker_scope_is_lazy_shared_and_closed_at_execution_end() {
        let mut context = ExecutionContext::default();
        let workers = context.worker_scope();
        let mut domain = context.fork_domain_with_observation(None);
        let body = context.fork_body(None);
        let stream = context.fork_stream(None);
        assert!(context.worker_handle().is_none());
        assert!(domain.worker_handle().is_none());
        let caller = std::thread::current().id();
        let threads = domain
            .run_parallel(1, |_| vec![|| std::thread::current().id()])
            .unwrap();
        assert_eq!(threads, [caller]);
        assert!(context.worker_handle().is_none());

        domain.run_parallel(2, |_| vec![|| (), || ()]).unwrap();
        let handle = context.worker_handle().unwrap();
        assert_eq!(handle.worker_count(), context.worker_limit().get());
        assert!(body.worker_handle().is_some());
        assert!(stream.worker_handle().is_some());
        drop(domain);
        assert!(handle.is_active());
        drop(workers);
        assert!(!handle.is_active());
        assert!(context.worker_handle().is_none());
        assert!(body.worker_handle().is_none());
    }

    #[test]
    fn direct_parallel_invocations_share_workers_with_prepared_children() {
        let mut context = ExecutionContext::default();
        let handles = context
            .run_parallel(2, |context| {
                (0..2)
                    .map(|_| {
                        let mut child = context.fork_body(None);
                        move || {
                            let handle = child.worker_handle().unwrap();
                            child.run_parallel(2, |_| vec![|| (), || ()]).unwrap();
                            assert!(handle.is_active());
                            handle
                        }
                    })
                    .collect()
            })
            .unwrap();
        assert!(handles.iter().all(|handle| !handle.is_active()));
        assert!(context.worker_handle().is_none());
    }

    #[test]
    fn serial_parallel_invocations_drain_before_resuming_a_panic() {
        let mut context = ExecutionContext::default();
        context.configure_worker_limit(NonZeroUsize::new(1).unwrap());
        let completed = Arc::new(AtomicUsize::new(0));
        let finished = completed.clone();
        let jobs: Vec<Box<dyn FnOnce() + Send>> = vec![
            Box::new(|| panic!("serial task panicked")),
            Box::new(move || {
                finished.fetch_add(1, Ordering::SeqCst);
            }),
        ];
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            context.run_parallel(2, |_| jobs)
        }));
        assert!(result.is_err());
        assert_eq!(completed.load(Ordering::SeqCst), 1);
        assert!(context.worker_handle().is_none());
    }

    impl TaskNode for EmitNode {
        fn execute(
            &self,
            _: Inputs,
            _ctx: &mut crate::ExecutionContext,
        ) -> Result<crate::NodeResult, NodeExecutionError> {
            Ok((self.0.clone()).into())
        }
    }

    struct CountNode(Arc<AtomicUsize>);

    impl TaskNode for CountNode {
        fn execute(
            &self,
            _: Inputs,
            _ctx: &mut crate::ExecutionContext,
        ) -> Result<crate::NodeResult, NodeExecutionError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok((Outputs::from([("value".into(), json!(true).into())])).into())
        }
    }

    fn port(name: &str, value_type: ValueType, required: bool) -> PortSpec {
        PortSpec::owned(name, value_type, required)
    }

    fn skip_output(context: &mut ExecutionContext, id: &str, name: &str) {
        let node = FlowNode {
            definition_id: id.into(),
            node: (),
            metadata: NodePorts {
                inputs: vec![],
                outputs: vec![port(name, ValueType::Any, false)],
            }
            .into(),
            output_keys: Default::default(),
        };
        context.outputs.publish(&node, None).unwrap();
    }

    #[test]
    #[cfg(feature = "async")]
    fn message_contexts_share_only_the_injected_executor() {
        let source = FlowNode {
            definition_id: "source".into(),
            node: (),
            metadata: NodePorts {
                inputs: vec![],
                outputs: vec![port("value", ValueType::Int64, true)],
            }
            .into(),
            output_keys: Default::default(),
        };
        let executor = Arc::default();
        let contexts = [1, 2].map(|value| {
            let mut context = ExecutionContext::for_message(
                &source,
                Outputs::from([("value".into(), json!(value).into())]).into(),
            )
            .unwrap();
            context.future_executor = Arc::clone(&executor);
            context
        });
        contexts[0].cancellation().cancel(
            crate::StreamExecutionSnafu {
                message: "first message cancelled",
            }
            .build(),
        );
        assert!(contexts[0].execute_future(async {}, None).is_err());
        assert!(contexts[1].execute_future(async {}, None).is_ok());
        for (index, context) in contexts.iter().enumerate() {
            assert_eq!(
                context.output("source.value").unwrap(),
                ContextValue::Value(&json!(index + 1).into())
            );
        }
    }

    #[test]
    fn inherited_message_services_share_invocation_state_without_overwriting_message_values() {
        let source = FlowNode {
            definition_id: "source".into(),
            node: (),
            metadata: NodePorts {
                inputs: vec![],
                outputs: vec![port("value", ValueType::Int64, true)],
            }
            .into(),
            output_keys: Default::default(),
        };
        let mut parent = ExecutionContext::default();
        parent.set_portals(BTreeMap::from([("tenant".into(), json!("acme").into())]));
        let frames = [1, 2].map(|value| {
            let mut context = ExecutionContext::for_message(
                &source,
                Outputs::from([("value".into(), json!(value).into())]).into(),
            )
            .unwrap();
            context.inherit_invocation(&parent);
            context
        });
        parent.cancellation().cancel(
            crate::StreamExecutionSnafu {
                message: "parent cancelled",
            }
            .build(),
        );
        for (index, frame) in frames.iter().enumerate() {
            assert!(frame.cancellation().failure().is_some());
            assert_eq!(frame.portals().get("tenant"), Some(&json!("acme").into()));
            assert_eq!(
                frame.output("source.value").unwrap(),
                ContextValue::Value(&json!(index + 1).into())
            );
        }
    }

    #[test]
    fn invocation_paths_preserve_parent_scopes_in_unobserved_bodies() {
        let mut context = ExecutionContext::default();
        let outer =
            ExecutionScope::new("outer", "%loop", 2, Outputs::new(), BTreeMap::new()).unwrap();
        context
            .run_scope(outer, |parent| {
                let mut child = parent.fork_body(None);
                let inner =
                    ExecutionScope::new("inner", "%iteration", 3, Outputs::new(), BTreeMap::new())
                        .unwrap();
                child.run_scope(inner, |child| {
                    let path = child.invocation_path();
                    assert_eq!(
                        path.iter()
                            .map(|entry| (entry.node_id(), entry.index().get()))
                            .collect::<Vec<_>>(),
                        [("outer", 2), ("inner", 3)]
                    );
                    assert_eq!(child.scope_path().len(), 1);
                    Ok::<_, WorkflowRunError>(())
                })
            })
            .unwrap();
        assert!(context.invocation_path().is_empty());
    }

    #[test]
    fn executing_node_identity_is_nested_and_restored_after_failure_or_panic() {
        let outer = FlowNode {
            definition_id: "outer".into(),
            node: (),
            metadata: Default::default(),
            output_keys: Default::default(),
        };
        let inner = FlowNode {
            definition_id: "inner".into(),
            node: (),
            metadata: Default::default(),
            output_keys: Default::default(),
        };
        let mut context = ExecutionContext::default();
        for panic in [false, true] {
            execute_generated_node_in_context(&outer, [], &mut context, &[], |_, context| {
                assert_eq!(context.current_node(), Some("outer"));
                assert!(
                    context
                        .fork_domain_with_observation(None)
                        .current_node()
                        .is_none()
                );
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    execute_generated_node_in_context(&inner, [], context, &[], |_, context| {
                        assert_eq!(context.current_node(), Some("inner"));
                        assert!(!panic, "synthetic panic");
                        crate::NodeExecutionFailedSnafu {
                            message: "synthetic failure",
                        }
                        .fail()
                    })
                }));
                assert!(result.is_err() || result.unwrap().is_err());
                assert_eq!(context.current_node(), Some("outer"));
                Ok(GeneratedNodeResult::Dynamic(Outputs::new().into()))
            })
            .unwrap();
            assert!(context.current_node().is_none());
        }
    }

    #[test]
    fn startup_inputs_follow_context_fork_and_scope_boundaries() {
        let node = FlowNode {
            definition_id: "target".into(),
            node: (),
            metadata: crate::NodeMetadata::new(NodePorts {
                inputs: vec![port("value", ValueType::Int64, true)],
                outputs: vec![],
            }),
            output_keys: Default::default(),
        };
        let schema = serde_json::from_value(json!({
            "inputs": {"target": {"value": {"type": "int", "required": true}}},
            "stdin": {}
        }))
        .unwrap();
        let mut context = ExecutionContext::default();
        context.set_workflow_arguments(
            crate::WorkflowArguments::try_from(json!({"target.value": 1})).unwrap(),
        );
        context.bind_workflow_inputs(&schema).unwrap();
        let mut domain = context.fork_domain_with_observation(None);
        for mut child in [context.fork_stream(None), context.fork_body(None)] {
            assert!(child.event_inputs(&node, &[]).unwrap().unwrap().is_empty());
        }
        let scope =
            ExecutionScope::new("loop", "%loop", 0, Outputs::new(), BTreeMap::new()).unwrap();
        context
            .run_scope(scope, |context| {
                assert!(context.event_inputs(&node, &[])?.unwrap().is_empty());
                Ok(())
            })
            .unwrap();
        assert_eq!(
            context.event_inputs(&node, &[]).unwrap().unwrap()["value"],
            json!(1)
        );
        context.set_workflow_arguments(
            crate::WorkflowArguments::try_from(json!({"target.value": 2})).unwrap(),
        );
        assert!(
            context
                .event_inputs(&node, &[])
                .unwrap()
                .unwrap()
                .is_empty()
        );
        context.bind_workflow_inputs(&schema).unwrap();
        assert_eq!(
            context.event_inputs(&node, &[]).unwrap().unwrap()["value"],
            json!(2)
        );
        assert_eq!(
            domain.event_inputs(&node, &[]).unwrap().unwrap()["value"],
            json!(1)
        );
    }

    #[test]
    fn event_and_generated_inputs_share_skip_errors_and_partial_failure_snapshots() {
        for (case, boundary_marking) in ["ready", "skipped", "missing", "wrong_type"]
            .into_iter()
            .flat_map(|case| [false, true].map(|marking| (case, marking)))
        {
            let mut node = FlowNode {
                definition_id: "target".into(),
                node: (),
                metadata: crate::NodeMetadata::new(NodePorts {
                    inputs: vec![port("value", ValueType::Int64, true)],
                    outputs: vec![],
                }),
                output_keys: Default::default(),
            };
            if boundary_marking {
                node.metadata.input_bindings.insert(
                    "value".into(),
                    crate::InputBinding {
                        secret: true,
                        ..Default::default()
                    },
                );
            }
            let value = if case == "ready" {
                Value::from(42)
            } else {
                Value::from("wrong type")
            };
            let value = if boundary_marking {
                value
            } else {
                value.into_secret()
            };
            let expected = value.clone().into_secret();
            let mut context = ExecutionContext::default();
            context
                .outputs
                .set_value("source.value".into(), value.clone());
            if matches!(case, "skipped" | "missing") {
                skip_output(&mut context, "gate", "value");
            } else {
                context
                    .outputs
                    .set_value("gate.value".into(), Value::from(true));
            }
            let mut dependencies = vec![
                crate::FlowDependency {
                    exclusive: false,
                    input: Some("value".into()),
                    source_node: "source".into(),
                    source_output: "value".into(),
                    source_key: "source.value".into(),
                },
                crate::FlowDependency {
                    exclusive: false,
                    input: None,
                    source_node: "gate".into(),
                    source_output: "value".into(),
                    source_key: "gate.value".into(),
                },
            ];
            if case == "missing" {
                dependencies.push(crate::FlowDependency {
                    exclusive: false,
                    input: None,
                    source_node: "absent".into(),
                    source_output: "value".into(),
                    source_key: "absent.value".into(),
                });
            }
            let event = context.event_inputs(&node, &dependencies);
            let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
            let received = captured.clone();
            context.set_snapshot_recorder(crate::SnapshotRecorder::new(move |event| {
                received.lock().unwrap().push(event)
            }));
            let task = execute_generated_node_in_context(
                &node,
                dependencies.iter().map(crate::FlowDependency::borrowed),
                &mut context,
                &[],
                |inputs, _| {
                    assert_eq!(case, "ready");
                    assert!(inputs["value"].ptr_eq(&expected));
                    Ok(GeneratedNodeResult::Dynamic(Outputs::new().into()))
                },
            );
            let snapshot = captured.lock().unwrap().pop().unwrap().snapshot;
            assert_eq!(snapshot.inputs["value"], json!("[REDACTED]"));
            match (event, task) {
                (Ok(Some(inputs)), Ok(())) => {
                    assert_eq!(case, "ready");
                    assert!(inputs["value"].ptr_eq(&expected));
                    assert_eq!(snapshot.outcome, crate::SnapshotOutcome::Succeeded);
                }
                (Ok(None), Ok(())) => {
                    assert_eq!(case, "skipped");
                    assert_eq!(snapshot.outcome, crate::SnapshotOutcome::Skipped);
                }
                (Err(event), Err(task)) => {
                    assert_eq!(event.to_string(), task.to_string());
                    assert_eq!(snapshot.outcome, crate::SnapshotOutcome::Failed);
                    assert!(matches!(
                        (&task, case),
                        (WorkflowRunError::Dependency { .. }, "missing")
                            | (WorkflowRunError::InputType { .. }, "wrong_type")
                    ));
                }
                _ => panic!("event and task resolution diverged for {case}"),
            }
        }
    }

    #[test]
    fn domain_merge_preserves_secret_only_scope_updates() {
        let public = Value::from("credential");
        let scope = ExecutionScope::new(
            "loop",
            "%loop",
            0,
            Outputs::from([("token".into(), public.clone())]),
            BTreeMap::from([("token".into(), ValueType::String)]),
        )
        .unwrap();
        let mut target = ExecutionContext::default();
        target.scopes.push(scope);
        target
            .outputs
            .set_value("%loop.token".into(), public.clone());
        let mut source = target.fork_domain_with_observation(None);
        source.scopes[0]
            .variables
            .insert("token".into(), public.into_secret());
        target.merge_domain_outputs::<()>(&source, std::iter::empty::<&FlowNode<()>>());
        assert!(target.scope_values().unwrap()["token"].is_secret());
        let ContextValue::Value(value) = target.output("%loop.token").unwrap() else {
            panic!("scope output must be available");
        };
        assert!(value.is_secret());
    }

    #[test]
    fn scoped_execution_restores_parent_state_after_failure_and_unwind() {
        for unwinds in [false, true] {
            let mut state = ExecutionContext::default();
            state
                .outputs
                .set_value("parent.value".into(), json!(9).into());
            let typed = FlowNode {
                definition_id: "typed".into(),
                node: (),
                metadata: NodePorts {
                    inputs: vec![],
                    outputs: vec![port("value", ValueType::Int64, true)],
                }
                .into(),
                output_keys: Default::default(),
            };
            state
                .outputs
                .publish_generated(
                    &typed,
                    Some(GeneratedNodeResult::Typed {
                        produced: vec!["value"],
                        skipped: BTreeSet::new(),
                        loop_summary: None,
                    }),
                )
                .unwrap();
            let types = BTreeMap::from([("count".into(), ValueType::Int64)]);
            let source = crate::prepared_scope_source("input", &types)
                .into_task()
                .unwrap();
            let scope = ExecutionScope::new(
                "scope",
                "input",
                0,
                Outputs::from([("count".into(), json!(7).into())]),
                types,
            )
            .unwrap();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                state.run_scope(scope, |state| {
                    assert!(state.output("parent.value").is_err());
                    assert!(state.output_available("typed", "value").is_err());
                    execute_node_in_context(&source, &[], state)?;
                    let nested = ExecutionScope::new(
                        "nested",
                        "nested_input",
                        0,
                        Outputs::new(),
                        BTreeMap::new(),
                    )
                    .unwrap();
                    state.run_scope(nested, |_| {
                        if unwinds {
                            panic!("body panicked");
                        }
                        ContextSnafu {
                            definition_id: "body",
                            message: "body failed",
                        }
                        .fail::<()>()
                    })?;
                    Ok(())
                })
            }));
            if unwinds {
                assert!(result.is_err());
            } else {
                assert!(result.unwrap().is_err());
            }
            assert_eq!(
                state.output("parent.value").unwrap(),
                ContextValue::Value(&Value::from(9))
            );
            assert!(state.output("input.count").is_err());
            assert!(state.output_available("typed", "value").unwrap());
            assert!(state.scopes.is_empty());
        }
    }

    #[test]
    fn rejects_a_bad_output_without_publishing_any_result() {
        let node = FlowNode::new(
            "producer",
            crate::PreparedNode::from_parts(
                crate::NodeExecution::Task(Box::new(EmitNode(Outputs::from([
                    ("good".into(), json!(1).into()),
                    ("bad".into(), json!("wrong").into()),
                    ("later".into(), json!(false).into()),
                ])))),
                NodePorts {
                    inputs: vec![],
                    outputs: vec![
                        port("good", ValueType::Int64, true),
                        port("bad", ValueType::Int64, true),
                    ],
                },
            ),
        )
        .into_task()
        .unwrap();
        let mut context = ExecutionContext::default();
        let error = execute_node_in_context(&node, &[], &mut context).unwrap_err();
        assert!(matches!(
            &error,
            WorkflowRunError::OutputType { definition_id, output, .. }
                if definition_id.as_str() == "producer" && output == "bad"
        ));
        let source = error
            .source()
            .unwrap()
            .downcast_ref::<crate::TypeMismatch>()
            .unwrap();
        assert_eq!(source.path, "");
        assert_eq!(source.expected, ValueType::Int64);
        assert_eq!(source.actual, "string");
        let message = error.to_string();
        assert!(message.contains("producer") && message.contains("output `bad`"));
        assert!(message.contains("expected int64, found string"));
        assert!(context.output("producer.good").is_err());
        assert!(context.output("producer.bad").is_err());
    }

    #[test]
    fn rejects_a_nested_dynamic_input_before_invoking_the_target() {
        let calls = Arc::new(AtomicUsize::new(0));
        let node = FlowNode::new(
            "consumer",
            crate::PreparedNode::from_parts(
                crate::NodeExecution::Task(Box::new(CountNode(Arc::clone(&calls)))),
                NodePorts {
                    inputs: vec![port(
                        "payload",
                        ValueType::List(Box::new(ValueType::Map(Box::new(ValueType::Int64)))),
                        true,
                    )],
                    outputs: vec![port("value", ValueType::Boolean, true)],
                },
            ),
        )
        .into_task()
        .unwrap();
        let mut context = ExecutionContext::default();
        context.outputs.set_value(
            "source.value".into(),
            json!([{"count": 1}, {"count": "two"}]).into(),
        );
        let dependency = ExecutionDependency {
            exclusive: false,
            input: Some("payload"),
            source_node: "source",
            source_output: "value",
            source_key: "source.value".into(),
        };
        let error = execute_node_in_context(&node, &[dependency], &mut context).unwrap_err();
        assert!(matches!(
            &error,
            WorkflowRunError::InputType { definition_id, input, .. }
                if definition_id.as_str() == "consumer" && input == "payload"
        ));
        let source = error
            .source()
            .unwrap()
            .downcast_ref::<crate::TypeMismatch>()
            .unwrap();
        assert_eq!(source.path, "/1/count");
        assert_eq!(source.expected, ValueType::Int64);
        assert_eq!(source.actual, "string");
        let message = error.to_string();
        assert!(message.contains("consumer") && message.contains("input `payload`"));
        assert!(message.contains("/1/count") && message.contains("expected int64"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(context.output("consumer.value").is_err());
    }

    #[test]
    fn rejects_an_undeclared_direct_flow_input() {
        let calls = Arc::new(AtomicUsize::new(0));
        let node = FlowNode::new(
            "consumer",
            crate::PreparedNode::from_parts(
                crate::NodeExecution::Task(Box::new(CountNode(Arc::clone(&calls)))),
                NodePorts {
                    inputs: vec![],
                    outputs: vec![port("value", ValueType::Boolean, true)],
                },
            ),
        )
        .into_task()
        .unwrap();
        let mut context = ExecutionContext::default();
        context
            .outputs
            .set_value("source.value".into(), json!(1).into());
        let dependency = ExecutionDependency {
            exclusive: false,
            input: Some("unexpected"),
            source_node: "source",
            source_output: "value",
            source_key: "source.value".into(),
        };
        let error = execute_node_in_context(&node, &[dependency], &mut context)
            .unwrap_err()
            .to_string();
        assert!(error.contains("consumer") && error.contains("undeclared input `unexpected`"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(context.output("consumer.value").is_err());
    }

    #[test]
    fn loop_assignment_preserves_nested_type_mismatch_sources() {
        let value_type = ValueType::List(Box::new(ValueType::Map(Box::new(ValueType::Int64))));
        let scope = ExecutionScope::new(
            "repeat",
            crate::LOOP_SOURCE_ID,
            0,
            Outputs::from([("count".into(), json!([{ "count": 1 }]).into())]),
            BTreeMap::from([("count".into(), value_type)]),
        )
        .unwrap();
        let node = crate::prepared_loop_assign("assign", "count", ValueType::Any)
            .into_task()
            .unwrap();
        let mut context = ExecutionContext::default();
        let error = context
            .run_scope(scope, |context| {
                context
                    .outputs
                    .set_value("source.value".into(), json!([{ "count": "wrong" }]).into());
                let result = execute_node_in_context(
                    &node,
                    &[ExecutionDependency {
                        exclusive: false,
                        input: Some("value"),
                        source_node: "source",
                        source_output: "value",
                        source_key: "source.value".into(),
                    }],
                    context,
                );
                assert!(context.pending_loop_write.is_none());
                result
            })
            .unwrap_err();
        assert!(matches!(
            &error,
            WorkflowRunError::NodeExecution { definition_id, .. }
                if definition_id.as_str() == "assign"
        ));
        let source = error.source().unwrap();
        assert!(matches!(
            source.downcast_ref::<NodeExecutionError>(),
            Some(NodeExecutionError::LoopVariableType { variable, .. }) if variable == "count"
        ));
        let mismatch = source
            .source()
            .unwrap()
            .downcast_ref::<Box<crate::TypeMismatch>>()
            .unwrap();
        assert_eq!(mismatch.path, "/0/count");
        assert_eq!(mismatch.expected, ValueType::Int64);
        assert_eq!(mismatch.actual, "string");
        assert!(error.to_string().contains("Loop variable `count`"));
    }

    #[test]
    fn output_selection_preserves_lookup_sources() {
        let mut context = ExecutionContext::default();
        for optional in [false, true] {
            let error = context
                .select_output("result", "source", "missing", optional)
                .unwrap_err();
            assert!(matches!(
                &error,
                WorkflowRunError::OutputSelection { definition_id, output, .. }
                    if definition_id.as_str() == "source" && output == "result"
            ));
            assert!(matches!(
                error.source().unwrap().downcast_ref::<NodeExecutionError>(),
                Some(NodeExecutionError::ExecutionFailed { message })
                    if message == "missing context output `source.missing`"
            ));
            assert!(error.to_string().contains("workflow output `result`"));
        }
    }

    #[test]
    fn skips_without_type_checks_but_keeps_missing_output_precedence() {
        let calls = Arc::new(AtomicUsize::new(0));
        let node = FlowNode::new(
            "consumer",
            crate::PreparedNode::from_parts(
                crate::NodeExecution::Task(Box::new(CountNode(Arc::clone(&calls)))),
                NodePorts {
                    inputs: vec![port("payload", ValueType::Int64, true)],
                    outputs: vec![port("value", ValueType::Boolean, true)],
                },
            ),
        )
        .into_task()
        .unwrap();
        let skipped = ExecutionDependency {
            exclusive: false,
            input: Some("payload"),
            source_node: "branch",
            source_output: "off",
            source_key: "branch.off".into(),
        };
        let mut context = ExecutionContext::default();
        skip_output(&mut context, "branch", "off");
        for input in [None, Some("payload")] {
            let missing = ExecutionDependency {
                exclusive: false,
                input,
                source_node: "source",
                source_output: "missing",
                source_key: "source.missing".into(),
            };
            let error = execute_node_in_context(&node, &[skipped.clone(), missing], &mut context)
                .unwrap_err();
            assert!(matches!(
                &error,
                WorkflowRunError::Dependency { definition_id, input: actual, .. }
                    if definition_id.as_str() == "consumer"
                        && actual == input.unwrap_or("<control>")
            ));
            assert!(matches!(
                error.source().unwrap().downcast_ref::<NodeExecutionError>(),
                Some(NodeExecutionError::ExecutionFailed { message })
                    if message == "missing context output `source.missing`"
            ));
            assert!(error.to_string().contains("source.missing"));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(context.output("consumer.value").is_err());

        execute_node_in_context(&node, &[skipped], &mut context).unwrap();
        assert!(matches!(
            context.output("consumer.value").unwrap(),
            ContextValue::Skipped
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    struct AlternatingNode(AtomicUsize);

    impl TaskNode for AlternatingNode {
        fn execute(
            &self,
            _: Inputs,
            _ctx: &mut crate::ExecutionContext,
        ) -> Result<crate::NodeResult, NodeExecutionError> {
            let value = if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                json!("wrong")
            } else {
                json!(42)
            };
            Ok((Outputs::from([("value".into(), value.into())])).into())
        }
    }

    #[test]
    fn a_failed_run_does_not_poison_the_next_run() {
        let flow = Flow::from_plan(
            vec![FlowNode::new(
                "source",
                crate::PreparedNode::from_parts(
                    crate::NodeExecution::Task(Box::new(AlternatingNode(AtomicUsize::new(0)))),
                    NodePorts {
                        inputs: vec![],
                        outputs: vec![port("value", ValueType::Int64, true)],
                    },
                ),
            )]
            .into_iter()
            .map(|node| node.into_task().unwrap())
            .collect(),
            crate::FlowPlan {
                connections: vec![].into(),
                dependencies: vec![std::borrow::Cow::Owned(vec![])].into(),
                execution_order: vec![crate::NodeId::new(0)].into(),
                outputs: vec![crate::FlowOutput {
                    name: "result".into(),
                    node_id: crate::NodeId::new(0),
                    port: "value".into(),
                    optional: false,
                    key: "source.value".into(),
                }]
                .into(),
                execution_domains: crate::ExecutionDomains::from_parts(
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
            },
            Default::default(),
        );
        assert!(
            flow.execute()
                .unwrap_err()
                .to_string()
                .contains("expected int64")
        );
        assert_eq!(flow.execute().unwrap()["result"], json!(42));
    }

    #[test]
    fn checks_any_source_before_a_refined_consumer_runs() {
        for (value, succeeds) in [(json!(21), true), (json!("21"), false)] {
            let calls = Arc::new(AtomicUsize::new(0));
            let flow = Flow::from_plan(
                vec![
                    FlowNode::new(
                        "source",
                        crate::PreparedNode::from_parts(
                            crate::NodeExecution::Task(Box::new(EmitNode(Outputs::from([(
                                "value".into(),
                                value.into(),
                            )])))),
                            NodePorts {
                                inputs: vec![],
                                outputs: vec![port("value", ValueType::Any, true)],
                            },
                        ),
                    ),
                    FlowNode::new(
                        "consumer",
                        crate::PreparedNode::from_parts(
                            crate::NodeExecution::Task(Box::new(CountNode(Arc::clone(&calls)))),
                            NodePorts {
                                inputs: vec![port("payload", ValueType::Int64, true)],
                                outputs: vec![port("value", ValueType::Boolean, true)],
                            },
                        ),
                    ),
                ]
                .into_iter()
                .map(|node| node.into_task().unwrap())
                .collect(),
                crate::FlowPlan {
                    connections: vec![crate::FlowConnection {
                        exclusive: false,
                        from_node: crate::NodeId::new(0),
                        from_output: "value".into(),
                        to_node: crate::NodeId::new(1),
                        to_input: "payload".into(),
                    }]
                    .into(),
                    dependencies: vec![
                        std::borrow::Cow::Owned(vec![]),
                        std::borrow::Cow::Owned(vec![crate::FlowDependency {
                            exclusive: false,
                            input: Some("payload".into()),
                            source_node: "source".into(),
                            source_output: "value".into(),
                            source_key: "source.value".into(),
                        }]),
                    ]
                    .into(),
                    execution_order: vec![crate::NodeId::new(0), crate::NodeId::new(1)].into(),
                    outputs: vec![crate::FlowOutput {
                        name: "result".into(),
                        node_id: crate::NodeId::new(1),
                        port: "value".into(),
                        optional: false,
                        key: "consumer.value".into(),
                    }]
                    .into(),
                    execution_domains: crate::ExecutionDomains::from_parts(
                        vec![crate::ExecutionDomain {
                            id: 0,
                            nodes: vec![crate::NodeId::new(0), crate::NodeId::new(1)].into(),
                            positions: vec![0, 1].into(),
                            predecessors: vec![].into(),
                            successors: vec![].into(),
                            first_position: 0,
                            snapshot_visibility: crate::OutputVisibility::Borrowed(&[]),
                        }]
                        .into(),
                        vec![std::borrow::Cow::Owned(vec![])].into(),
                    ),
                },
                Default::default(),
            );
            if succeeds {
                assert_eq!(flow.execute().unwrap()["result"], json!(true));
                assert_eq!(calls.load(Ordering::SeqCst), 1);
            } else {
                let error = flow.execute().unwrap_err().to_string();
                assert!(error.contains("consumer") && error.contains("input `payload`"));
                assert_eq!(calls.load(Ordering::SeqCst), 0);
            }
        }
    }

    #[test]
    fn scoped_portal_calls_overlay_descendants_without_mutating_parent() {
        let mut parent = ExecutionContext::default();
        parent.set_portals(BTreeMap::from([
            ("tenant".into(), json!("root").into()),
            ("policy".into(), json!({"window": 100}).into()),
        ]));
        let secret = crate::ValueRef::from(json!({"window": 10})).into_secret();
        let overrides = BTreeMap::from([("policy".into(), secret.clone())]);

        parent
            .run_call_with_portals("call", Default::default(), &overrides, &[], |child| {
                assert_eq!(child.portals().get("tenant"), Some(&json!("root").into()));
                let policy = child.portals().get("policy").unwrap();
                assert_eq!(policy, &secret);
                assert!(policy.is_secret());
                child.run_flow_with_portals(
                    "nested",
                    Default::default(),
                    &BTreeMap::from([("extra".into(), json!(true).into())]),
                    None,
                    &[],
                    |grandchild| {
                        assert_eq!(
                            grandchild.portals().get("tenant"),
                            Some(&json!("root").into())
                        );
                        assert_eq!(grandchild.portals().get("policy"), Some(&secret));
                        assert_eq!(grandchild.portals().get("extra"), Some(&json!(true).into()));
                        Ok(())
                    },
                )?;
                assert!(!child.portals().contains_key("extra"));
                Ok(())
            })
            .unwrap();

        parent
            .run_external_flow("ext", Default::default(), |child| {
                assert_eq!(
                    child.portals().get("policy"),
                    Some(&json!({"window": 100}).into())
                );
                Ok(())
            })
            .unwrap();
        parent
            .run_external_flow_with_portals("ext", Default::default(), &overrides, |child| {
                assert_eq!(child.portals().get("tenant"), Some(&json!("root").into()));
                assert_eq!(child.portals().get("policy"), Some(&secret));
                Ok(())
            })
            .unwrap();

        assert_eq!(parent.portals().get("tenant"), Some(&json!("root").into()));
        assert_eq!(
            parent.portals().get("policy"),
            Some(&json!({"window": 100}).into())
        );
        assert!(!parent.portals().contains_key("extra"));
    }
}
