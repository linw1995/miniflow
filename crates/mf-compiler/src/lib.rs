mod calls;
mod flow_bindings;
mod flow_sources;
pub use flow_sources::{
    FlowDiscovery, FlowResolutionError, FlowSourceBundle, ResolvedWorkflow,
    discover_flows_with_registry, load_embedded_workflow, load_workflow,
    load_workflow_with_registry, resolve_flows, resolve_flows_with_registry,
};
#[cfg(feature = "actor")]
mod actor_cache;
#[cfg(feature = "codegen")]
mod cache;
#[cfg(feature = "codegen")]
mod compatibility;
mod compiler;
mod construction;
#[cfg(feature = "codegen")]
mod dependency_project;
#[cfg(feature = "codegen")]
mod embedding;
#[cfg(feature = "codegen")]
mod inputs;
mod iteration;
pub use iteration::ScopeStructureError;
#[cfg(feature = "codegen")]
mod fixed;
#[cfg(feature = "codegen")]
mod literals;
mod loops;
mod lowering;
#[cfg(feature = "codegen")]
mod pipeline;
mod plan;
mod routers;
#[cfg(feature = "codegen")]
mod state;
mod streaming;
#[cfg(feature = "codegen")]
mod typed_plan;

// Generated modules use the compiler's runtime so host dependency renames stay hygienic.
#[doc(hidden)]
pub use mf_runtime as __runtime;

/// Include a workflow emitted by the build-time `embed_workflows` helper.
///
/// The module exposes `plan(registry)`, `manifest(registry)`, `prepare_workflow`, and
/// `prepare_stream`. Declared children are resolved from embedded resources using the
/// supplied host registry, without filesystem access or build-linked node providers.
/// The macro is available without the `codegen` feature; execution uses the host's runtime APIs.
#[macro_export]
macro_rules! embed_workflow {
    ($visibility:vis mod $name:ident) => {
        $visibility mod $name {
            use $crate as mf_compiler;
            use $crate::__runtime as mf_runtime;
            include!(concat!(env!("OUT_DIR"), "/mf-embedded/", stringify!($name), "/workflow.rs"));
        }
    };
}

#[cfg(feature = "actor")]
pub use actor_cache::{
    ACTOR_CACHE_DIR_ENV, ActorCacheError, CachedActor, CachedActorInfo, THIN_RUNNER_CACHE_DIR_ENV,
    actor_cache_root_for_dependency, clean_cached_actors, default_thin_runner_cache_dir,
    find_cargo_workspace_root, fingerprint_dependency, global_actor_cache_root, list_cached_actors,
    local_actor_cache_root,
};
#[cfg(feature = "codegen")]
pub use cache::{BuildDirectory, CacheError, default_build_directory};
#[cfg(feature = "codegen")]
pub use compatibility::{RuntimeCompatibilityError, validate_runtime_identity};
pub use compiler::{
    CyclePath, DescriptionError, TypeInferenceState, WorkflowCompileError, WorkflowExecutionError,
    compile_definition, compile_resolved_definition, describe_compiled, describe_interface,
    describe_workflow_inputs, execute_compiled, execute_compiled_with_inputs, instantiate_compiled,
    instantiate_compiled_with_observation, plan_definition, plan_resolved_definition,
    plan_resolved_workflow, prepare_call_body, prepare_compiled_graph_with_layouts,
    prepare_definition, resolve_execution, resolve_nodes, structural_order, topological_order,
    validate_definition,
};
#[cfg(feature = "codegen")]
pub use dependency_project::{
    ActorCompileOptions, CompileMode, CoreRegistryFn, DependencyProjectError, RunnerOptions,
    SupportPackages, write_actor_host_project, write_dependency_project,
    write_dependency_project_with_options, write_thin_runner_project,
};
#[cfg(feature = "codegen")]
pub use embedding::{EmbedRequest, EmbeddingError, embed_workflows};
#[cfg(feature = "codegen")]
pub use inputs::{BuildInputs, InputError};
pub use mf_runtime::{
    ASSIGN_KIND, CALL_KIND, CallConfig, ContextReference, ContextValue, ControlEdgeDefinition,
    DefinitionId, DefinitionParseError, EXIT_LOOP_KIND, EdgeDefinition, ExclusiveInputError,
    ExecutionContext, Flow, FlowConnection, FlowNode, FlowOutput, FlowOutputs, FlowSource, Inputs,
    LOOP_KIND, LOOP_SOURCE_ID, LoopComparisonOperator, LoopConditionDefinition, LoopDefinition,
    LoopVariableDefinition, MAX_CALL_DEPTH, MAX_LOOP_DEPTH, MAX_LOOP_ITERATIONS, NodeBuildError,
    NodeDefinition, NodeDependency, NodeExecutionError, NodeFactory, NodeId, NodeMetadata,
    NodePorts, NodeRegistration, NodeRegistry, NodeRegistryError, NodeResult, OrderEdgeDefinition,
    OutputDerivation, OutputDerivationError, OutputReferenceDefinition, Outputs, PortSpec,
    PreparedNode, ROOT_SOURCE_ID, RunObservation, TaskNode, TypeCompatibility, TypeDepthError,
    TypeMismatch, ValueKind, ValueRef, ValueType, WorkflowDefinition, WorkflowDefinitionVersion,
    WorkflowOutputDefinition, WorkflowRunError, WorkflowVariablesError, deserialize_config,
    execute_node_in_context, output_id, select_context_output, validate_exclusive_inputs,
};
pub use mf_runtime::{IterationErrorPolicy, IterationMode};
pub use mf_runtime::{NodeExecution, PreparedStream, StreamExecution, StreamLimits};
#[cfg(feature = "codegen")]
pub use pipeline::{
    CompileRequest, PipelineError, cargo_command, compile_project, compile_project_with_mode,
    compile_project_with_options, resolve_project,
};
#[cfg(feature = "codegen")]
pub use plan::{CodegenOptions, GeneratedWorkflowArtifacts};
pub use plan::{CompiledWorkflow, PlanError};
#[cfg(feature = "codegen")]
pub use state::{BuildGuard, StateError, atomic_copy, atomic_write, write_if_changed};
pub use streaming::{instantiate_stream, start_stream};
#[cfg(feature = "codegen")]
pub use typed_plan::{
    TypedConnectionReport, TypedFallbackReason, TypedPlan, TypedSegment, plan_typed_segments,
};

pub use construction::{
    FlowBuildError, FlowBuilder, StreamBuildError, WorkflowBuildError, build_flow,
    build_stream_program, into_task, partition_execution_domains, prepare_stream,
    stream_workflow_inputs, validate_compiled_graph, validate_execution, validate_scope_bindings,
    validate_stream_limits, validate_success_connection, workflow_input_schema,
};
pub use mf_runtime::{
    FlowRuntime, RuntimeOptions, TaskFlowNode, WorkflowInputError, WorkflowInputSchema,
};

mod dependencies;
pub use dependencies::{ExecutionDependency, FlowDependency};
