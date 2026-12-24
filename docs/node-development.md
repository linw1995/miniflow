# Node development

## Repository developer tools

Providers used by repository tooling live under `tools/test-affected/nodes/`, not among built-in providers.
`mfn-test-affected` uses ordinary node contracts, is an unpublished workspace member,
and must not become a dependency of product packages. Its ordinary tests use local fixtures.

## Implement a node

Basic nodes share the `mfn-core` crate under `crates/builtin-nodes/core/`. Nodes with distinct dependencies belong in separate packages.

The optional [`mfn-code`](../crates/builtin-nodes/code/) package registers `builtin.code` with CEL expressions,
instance-specific typed inputs, and output types inferred by the CEL checker. A Flow must select the package
explicitly; `mfn-core` does not register this kind. See the [CEL examples](workflows.md#built-in-nodes).

The optional [`mfn-llm`](../crates/builtin-nodes/llm/) package registers `builtin.llm` with a required typed `messages` input,
a current assistant `message` output, and optional typed `delta` and `tool_call` streams. Select it explicitly to add its HTTP transport dependencies.
Its factory validates configuration without credentials or I/O; execution uses optional shared future driving.
The node also accepts function `tools` and explicit `tool_results`, both optional list inputs, and returns
tool calls in its current assistant message and its `tool_calls` output. The required `messages`
output is the generated zero-or-one-message addition: it is empty for captured failures without a
message, never an input echo or placeholder. Agent composition accumulates these additions and
ordered tool results, including the terminal assistant, without conflating them with request history.
The reusable `mf-chat.agent` consumes complete `params.messages` and exports its generated
assistant/tool additions as `append`, or `replace_context` with a compacted working list and the same
display additions. `mf-chat` uses these shared values for independent display and model-context
views; it does not define another message schema or infer records from internal model nodes.
Explicit results follow `messages`
in the provider request and must match pending assistant call IDs. Flows own history and persistence.
`ToolDefinition`, `ToolCall`, `ToolResult`, and `ToolCallEvent` are exported by `mfn_llm`;
`ChatMessage` derives `NodeEnum` with the `role` tag and has `System`, `User`, `Assistant`, and
`ToolResult` variants. Only the assistant variant carries `tool_calls`; the tool-result variant
requires `tool_call_id`. `ToolResult` converts into `ChatMessage::ToolResult` for caller-managed history.
Individual messages use `InputValue::decode` and `OutputValue::encode`; enclosing node contracts
continue to use `NodeValue`. `ChatMessage`, `ToolCall`, and `ToolResult` also implement Serde by
calling those same native codecs, so persisted JSON preserves strict role-specific fields, required
arguments, optional omission, and metadata. Use `mf_runtime::decode_unique_json` at bounded external
JSON byte boundaries to reject duplicate keys before typed decoding. Serialization retains business
values, including secret payloads, and rejects native Flow capabilities instead of redacting them
or writing placeholders.

`mfn_llm::validate_transcript` checks content, tool names, unique nonblank call IDs, and matching
results without provider configuration, request construction, or I/O. `TranscriptMode::Complete`
requires all calls to be resolved; `TranscriptMode::Partial` permits outstanding results only in the
final call batch. Both modes accept an empty transcript, so callers can validate an empty context
snapshot; model requests still require messages. `TranscriptError` reports the indexed failing path
and remains a typed source of request-preparation errors. Callers own additional rules such as a
final assistant answer and validate independent context/display views separately.
See [terminal conversations](workflows.md#llm-configuration-and-conversation-values) and
[tool calls](workflows.md#llm-tool-calls).

The optional [`mfn-deepseek`](../crates/builtin-nodes/deepseek/) package registers
`builtin.deepseek.search` and `builtin.deepseek.fetch`. Both are typed tasks using DeepSeek's
single-request JSON APIs, execution-time configuration templates, and the shared future-driving
contract. Preparation performs no credential reads or network I/O. See
[DeepSeek web search and fetch](workflows.md#deepseek-web-search-and-fetch).

The optional [`mfn-coding`](../crates/builtin-nodes/coding/) package registers its workspace file and
shell Tasks under `builtin.coding.*` on Linux and macOS. See [coding tools](coding-tools.md)
for their contracts and trust boundary.

The optional [`mfn-mcp`](../crates/builtin-nodes/mcp/) package registers `builtin.mcp.list_tools` and
`builtin.mcp.call_tool` for Streamable HTTP MCP servers using `rmcp`, execution-time configuration
templates, optional `progress` streaming, and cooperative cancellation. Preparation performs no
credential reads or network I/O. See [MCP Streamable HTTP client](workflows.md#mcp-streamable-http-client).

Providers can opt execution-only fields into `mf_runtime::ConfigTemplate`. Parse each selected field during
preparation, validate its `literal()` value when present, and add `references(field_name)` to the prepared
`NodeMetadata.context_references`. Resolve it against the invocation's `ExecutionContext` and validate the result
with the field's typed codec and domain rules before use. `resolve` returns a `ValueRef` preserving sensitivity.
Retain that value or explicitly inherit its metadata when publishing derived values; owned decoding does not
retain secret markers. Keep ports, bindings, execution kinds, and output derivations independent of templates.
The compiler requires explicit predecessor dependencies and applies the usual scope and message-domain checks.
See [configuration templates](workflows.md#configuration-templates) for the JSON syntax.

A task provider depends on `mf-runtime`, implements `TaskNode::execute`, and registers a factory through
`inventory::submit!`. `NodeRegistration` declares a unique `kind` and its construction requirements.
The factory returns a `PreparedNode` containing the executor and its `NodeMetadata`. See
[constant](../crates/builtin-nodes/core/src/constant.rs) and
[identity](../crates/builtin-nodes/core/src/identity.rs) for working registrations.

Reflected input contracts and stdin conditions must depend on the fixed configuration and selected provider,
not environment variables or process state. The generated build freezes them in the executable manifest, and
normal execution compares them with runtime preparation before dispatching nodes or reading sources.
Host and target implementations must expose the same configured interface even if executor initialization differs.
Initialization can still fail for an unavailable runtime resource; inspection returns the frozen interface without
initializing executors. Dynamic in-memory callers derive their interfaces normally and require no manifest.

`mfn-core` registers a subgraph factory for `loop.run`. The compiler prepares its body and passes
it to that factory, which constructs the complete Loop executor. A Flow using Loop must declare
`mfn-core` in its dependencies. `workflow.assign`, `loop.exit`, and `%loop` remain reserved
engine kinds. Version `2026-11-13` adds a definition-level `variables` field for invocation-local
state in finite callable Flows. The compiler injects the reserved `%root` source for it, so authors
never write a declaration node. `workflow.assign` is the reserved engine kind that writes that state;
the generic assignment also works inside Loop bodies. Version `2026-12-02` adds a definition-level
`portals` field for read-only values supplied by the host; the compiler injects the reserved `%portal`
source for it, and nested calls inherit the caller's values. Reserved kinds and the `%root` and
`%portal` source names cannot be registered or authored by plugins. Ordinary nodes inside a Loop body also require their
packages in `dependencies`.

## Registration contract

A plugin can register several unique kinds from one crate. Dependency aliases do not change these names. Linking must explicitly retain each plugin crate, for example with `extern crate plugin_alias as _;`; a `kind()` function is not required by the runtime API. The [external multi-node fixture](../crates/mf-compiler/tests/fixtures/multi-nodes/src/lib.rs) demonstrates this contract.

All plugins and the consumer must resolve the same `mf-runtime` package identity, including its version and source. Registrations from a different runtime identity are not entries in the consumer's inventory.

Factories validate configuration and construct instances during build validation and execution. Keep external I/O
and business side effects in `TaskNode::execute` or `StreamNode::execute`; build validation must not execute
the workflow. Manifest inspection reads the frozen graph and interface without calling factories.
Building a Rust plugin can execute its build scripts and procedural macros with the build user's permissions.

Use `NodeFactory::Plain` for a factory taking configuration and returning `PreparedNode`.
Use `NodeFactory::Subgraph { scope, flow_parameters, plain, prepared }` for executable child fields.
The `scope` declaration tells the compiler which frame a child executes in: `SubgraphScope::Loop`
for a mutable Loop frame, `SubgraphScope::Iteration` for an immutable item frame,
`SubgraphScope::Host` for a named host Flow, and `None` for an ordinary child Flow value.
The compiler derives `%loop`, `%iteration`, host selectors, and scope relationships from this
declaration rather than matching provider kind strings.
Its prepared factory takes `(id: &str, config: Value, children: BTreeMap<String, PreparedSubgraph>)`;
there is no separate execution-options argument. Set `flow_parameters` to `Config::flow_parameters`,
which extracts the present executable child values from the supplied configuration.
Call, Loop, Iteration, and custom providers all use this same map-based factory contract. Their child
fields contain complete Flow definitions in ordinary node configuration; Loop and Iteration no longer
have separate partial-body formats or a top-level `loop` field. The compiler resolves the selected
provider's declared fields and injects prepared children without a legacy-format adapter.
Missing or inappropriate body arguments fail during preparation; an executor is returned only after binding.
Factories and retained executors can call `PreparedSubgraph::input_metadata()` to inspect startup inputs
partitioned by independent, weakly connected Flow. Each entry lists that Flow's nodes and its input
schema. `PreparedSubgraph::inputs` remains the complete flat schema used for runtime binding.

### Subgraph container execution

Dynamic container providers implement `NodePortContract` for terminal ports and `SubgraphNode` for one
body-aware execution method. Return the prepared body from `SubgraphNode::body`, forward the supplied
`EmissionSink` through `SubgraphStream` when invoking it, and prepare the node with `PreparedNode::subgraph`:

```rust
use mf_runtime::{
    EmissionSink, ExecutionContext, Inputs, NodeExecutionError, NodePortContract,
    NodeResult, PreparedNode, PreparedSubgraph, SubgraphNode, SubgraphStream,
};

struct Container {
    body: PreparedSubgraph,
    // Configuration and terminal port contract omitted.
}

impl NodePortContract for Container {
    fn ports(&self) -> mf_runtime::NodePorts {
        // Reflect the container's configured terminal interface.
        mf_runtime::NodePorts::default()
    }
}

impl SubgraphNode for Container {
    fn body(&self) -> &PreparedSubgraph {
        &self.body
    }

    fn execute(
        &self,
        _inputs: Inputs,
        context: &mut ExecutionContext,
        sink: &mut dyn EmissionSink,
    ) -> Result<NodeResult, NodeExecutionError> {
        // Containers may instead establish a scope or invoke the body repeatedly.
        let mut stream = SubgraphStream::new("container", context, sink);
        Ok(self.body.execute_with_sink(context, &mut stream)?.into())
    }
}

fn prepare(body: PreparedSubgraph) -> Result<PreparedNode, mf_runtime::NodeBuildError> {
    PreparedNode::subgraph(
        Container { body },
        mf_runtime::NodeMetadata::default(),
    )
}
```

The constructor reflects stream outputs from the body and automatically selects ordinary Task or TaskStream
execution. Both modes call the same `SubgraphNode::execute`; terminal-only execution supplies `DiscardSink`.
Its `supports_success_dependencies` policy is forwarded in both modes. Providers do not need separate
`TaskNode` and `TaskStreamNode` adapters or a manual streaming branch in their factories. Invocation count,
scope isolation, error policies, and terminal result aggregation remain container-specific behavior.

`SubgraphStream` is also the shared delivery policy for container implementations. Sequential bodies use it
as an `EmissionSink`; concurrent bodies call `SubgraphStream::forward` and clone the supplied
`SubgraphStreamSender` for their workers. Forwarding uses a rendezvous and acknowledgment per emission,
keeps the borrowed sink on the caller thread, and applies backpressure without buffering complete body
streams. A delivery failure is returned to its producer and cancels the enclosing execution in both modes,
so container-specific failure policies cannot accidentally continue after an output can no longer be
delivered.

### Passed Flow lifecycle

`PreparedSubgraph` is a reusable Flow handle, not a running Event state. Its common lifecycle covers
Task, TaskStream, and Event bodies without merging their provider traits. A receiving Node chooses
invocation count, concurrency, output forwarding or discard, aggregation, and when to cancel.

- `start_in_context(context)` takes an owned, already scoped `ExecutionContext` and returns a
  `FlowInvocation`. Each Event invocation constructs fresh operator state through
  `PreparedSubgraph::from_stream_factory`.
- `recv()` returns a `FlowEmission` containing a `NodeResult`; Event emissions also retain their
  `MessageId`. Incremental output never doubles as the final business result.
- `cancellation()` exposes cooperative cancellation and wakes blocked runtime delivery. Dropping an
  unfinished invocation cancels it and joins its execution; custom synchronous bodies must cooperate.
- `join()` discards any unconsumed emissions before waiting, avoiding an unread bounded-output deadlock.
  It returns `Some(FlowOutputs)` for finite Task/TaskStream bodies and `None` for Event bodies. Always
  join to obtain the authoritative completion or failure, including after `recv()` returns `None`.

Invocation inputs are fixed at startup; this protocol does not add an externally writable Event input
channel or a `close_input` method. Cancellation of a running handle is invocation-local, while parent
cancellation propagates downward. A child business failure remains a completion error for its receiver
to handle; output-delivery failure still aborts the enclosing execution.

The borrowed `execute_with_sink` convenience retains synchronous execution for finite bodies. For an
Event body it drives a fresh instance, forwards selected emissions, and returns an empty terminal map
only after completion. This compatibility map is not a terminal Event business value. Sources closing
normally allow Event flush; cancellation interrupts execution instead and is never translated into
`UpstreamClosed`. Loop and Iteration can retain their finite-terminal-body requirements as consumer
policies, rather than imposing that restriction on every passed Flow handle.

## Select dependencies in a Flow

Declare plugin crates in the Flow's top-level `dependencies` object. The CLI generates imports for those packages and compiles a runner that validates and executes against the same registry. No predefined bundle or CLI rebuild is needed. See [workflow definitions](workflows.md) for registry, pinned Git, local-path, and feature syntax.

The CLI first checks graph structure, then builds the runner. The build script validates the selected providers. Unknown kinds,
duplicate registrations, invalid configuration, and incompatible ports fail before installation. The runner's
normal mode executes generated node calls; validation never calls `TaskNode::execute` or `StreamNode::execute`.

The [multi-node fixture](../crates/mf-compiler/tests/fixtures/multi-nodes/) demonstrates one external crate registering several kinds. The packaged CLI acceptance script in [release prerequisites](releases.md) builds it from a packaged registry source outside the checkout.

See the [contribution guide](../CONTRIBUTING.md) for local checks and [dependency license auditing](licensing.md) before distributing additional plugins.

## Input bindings

`NodeMetadata.input_bindings` associates input port names with `InputBinding` declarations
for environment fallback, a typed JSON default, and secret marking. Environment and default
sources are limited to top-level initial nodes. The compiler includes them in the frozen startup interface
and isolated task contract; preparation must never read the environment. Runtime binding
resolves sources and marks secret values before input observation. Ordinary nodes without
bindings keep their existing argument behavior. See [`builtin.parameters`](workflows.md#parameters).

Bindings containing only `secret: true` are also valid at ordinary node boundaries. The runtime
marks direct inputs, dependency values, and selected exclusive inputs before validation and
observation. Typed connections retain dynamic conversion when optimization would bypass marking.

## Instance metadata

Ports reflect the node's actual input and output contracts before execution. Fixed interfaces use
`TypedTaskNode`, `TypedEventNode`, and `TypedStreamNode`, whose execution methods consume or produce their
associated `Input` and `Output` types. `PreparedNode::typed_task`, `typed_event`, and `typed_stream` reflect both
contracts automatically and own boundary conversion. Fixed builtin factories do not supply port declarations or
implement `NodePortContract`. Dynamic task, event, and stream interfaces implement `NodePortContract::ports`,
reflecting their validated execution contracts. `PreparedNode::new`, `event`, and `stream` obtain ports from that contract and return
`Result<PreparedNode, NodeBuildError>`. All these constructors reject factory-supplied input or output declarations,
including identical declarations. Other metadata remains factory-supplied.

Dynamic reflection uses validated executor contracts rather than an independent configuration port list.
The [Code node](../crates/builtin-nodes/code/src/lib.rs) reflects its input conversion types and checked output
programs; IfElse reflects its executable branches, and Loop reflects its validated variable contract.
Use `PortSpec::owned` for dynamic names. Names must be nonempty and unique within each direction.

Factories can populate `NodeMetadata.output_derivations` for fixed or forwarded outputs. Use
`OutputDerivation::literal("value", value)` for a configured JSON value, or
`OutputDerivation::forward_input("value", "input")` when the output always equals that input. An empty derivation list
retains declared port types. Derivations must depend only on configuration and
must describe the actual result whenever the output is produced. Validation rejects references to undeclared ports,
duplicate output derivations, and literal values that conflict with the output's declared type. A plugin that advertises
an inaccurate derivation can cause an incorrect compile-time decision; runtime port checks still reject values outside
resolved types.

`ValueType::infer_json(&value)` derives a bounded port type for a configured JSON value. It uses refined scalar,
homogeneous list, and homogeneous map types when possible, and broad `Number`, `Array`, or `Object` where a precise
descriptor is unavailable. Known JSON values remain available as separate evidence, so a mixed array can still cause a
compile-time mismatch on a typed target. The [constant](../crates/builtin-nodes/core/src/constant.rs) and
[identity](../crates/builtin-nodes/core/src/identity.rs) nodes demonstrate both derivation forms.

Port types include the broad JSON categories `Any`, `Null`, `Boolean`, `Number`, `String`, `Array`, and `Object`, plus `Int64`, `Uint64`, `Usize`, `Float32`, `Float64`, and recursive `List(T)`, `Map(T)`, and `Nullable(T)`. `Map(T)` describes an object with string keys and values of type `T`. Use `PortSpec::new` for static names and `PortSpec::owned` for generated names when constructing metadata:

```rust
let items = ValueType::List(Box::new(ValueType::Int64));
let input = PortSpec::owned("items", items, true);
```

Recursive types make `ValueType` cloneable but no longer `Copy`. Rust callers that previously moved a type from a borrowed port descriptor must borrow it or call `.clone()`.

Connection validation accepts statically safe widening and runtime-checked narrowing from broad or `Any` sources. For
example, an `Any` output can feed an `Int64` input; the consumer runs only if the actual JSON value is a signed integer.
Concrete conflicts such as `String` to `Int64` are rejected during compilation. Direct callers matching
`WorkflowCompileError::IncompatiblePortTypes` now receive boxed `ValueType` fields and can dereference or clone them.
Rebuild plugins against the matching runtime package and correct declarations that do not describe their produced values.

Declare context reads in `NodeMetadata.context_references`. Each `ContextReference` contains a qualified output ID and a diagnostic label, such as a branch ID. Validation resolves exact `${node_id}.${output_name}` keys and requires the producer to be a strict ancestor through explicit dependencies. References do not add edges. Ambiguous qualified IDs are rejected with both source pairs.

## Context-aware execution

### Optional future execution

Providers needing asynchronous operations enable `mf-runtime/async` and call
`ExecutionContext::execute_future(future, deadline)`. The deadline is an optional monotonic `Instant`.
The facility drives the owned future on the invoking synchronous thread, honoring workflow cancellation and
deadlines before polling or returning its result. Provider errors remain the future's result; infrastructure
errors retain typed sources in `FutureExecutionError`. Ordinary result conversion and publication still follow.
Providers can call `ExecutionContext::check_future_limits(deadline)` between synchronous setup and conversion phases
without initializing a backend.

The default runtime features contain no future executor. `async` uses a portable blocking executor without
adding Tokio. The optional `tokio` feature also enables `async`, selecting a lazy managed runtime shared by
domain, Loop, Iteration, and stream context forks. Its root or caller-owned execution context retains it until
the scope ends. Node preparation does not start a runtime. Cargo features unify for the resolved runtime package.

Future driving occupies a synchronous workflow thread while the operation is pending. Async hosts must call
synchronous workflow APIs from a blocking thread; nested portable executor entry and managed execution inside
Tokio return typed failures. Portable execution cannot inspect arbitrary third-party executor contexts.
The managed backend conservatively rejects any entered Tokio handle, including its `spawn_blocking` threads.
Use an independent OS thread, such as `std::thread::spawn`, for managed synchronous execution from a Tokio host.
The executor is distinct from an I/O reactor: a selected HTTP transport can introduce its own runtime dependency
or a process-wide fallback even when workflow-managed Tokio is disabled.

### Unified value structs

Use `NodeValue` to declare one owned named-port contract for either task role:

```rust
use mf_runtime::{NodeValue, NodeValues};

#[derive(NodeValue)]
struct Message {
    text: String,
    #[value(rename = "request.limit")]
    limit: Option<i64>,
}

let message = Message::from_values(NodeValues::from([("text".into(), "hello".into())]))?;
let values = message.into_values()?;
assert_eq!(values["text"].as_str(), Some("hello"));
```

The same struct can be a task's `Input`, `Output`, or both. The derive generates one `ports()` declaration,
`from_values`, and `into_values`, plus explicit adapters for the existing `NodeInputs` and `NodeOutputs` contracts.
Existing directional derives and manual implementations remain supported. When importing multiple contract traits,
qualify the shared declaration as `<Message as NodeValue>::ports()`.

`NodeValues`, `Inputs`, and `Outputs` name the same dynamic map. Conversion preserves the strict scalar,
collection, optional-port, shared-value, and typed error semantics described below. Use
`#[value(runtime = "::runtime_alias")]` for a renamed runtime dependency. Value attributes are independent of Serde.
The derive also implements `InputValue`, `InputField`, and `OutputValue`, so a value struct can be a nested
field or an element of `Vec<T>` and `BTreeMap<String, T>`. Nested structs use the broad `Object` descriptor;
their codecs enforce declared field names, requiredness, and field types. Optional fields retain omission
semantics, and unknown fields are rejected. Nested failures retain JSON Pointer paths and typed sources.
These object codecs do not certify custom structs for typed generation.
Remove equivalent manual codec implementations when adopting the derive. Manual `NodeValue` implementations remain
responsible for their own nested value codecs.

`TypeMismatch` includes variants for scalar mismatches and nested input/output failures. Its `path`,
`expected`, and `actual` details remain readable through dereferencing. Direct construction and struct patterns must
use its enum variants; construct scalar mismatches with `TypeMismatch::Value { details: TypeMismatchDetails { ... } }`.

### Callable values on ordinary ports

Use `FlowValue` for a callable input or output, not `serde_json::Value` or a string reference:

```rust
use mf_runtime::{FlowValue, NodeValue};

#[derive(NodeValue)]
struct ApplyInput {
    policy: FlowValue,
    value: i64,
}
```

The generated codecs declare `ValueType::Flow` and transfer the native capability without Serde.
Cloning or forwarding it preserves the prepared body; it does not execute the body or capture the
producer's execution context. `FlowValue::new(prepared_body)` creates a capability from a
`PreparedSubgraph`; an explicit Flow-typed `builtin.constant` performs equivalent preparation for
fixed values in authored definitions. `builtin.parameters` declares Flow-valued parameters supplied by
native code or enclosing input edges. Use `workflow.call` in input-call mode to invoke a received value,
with explicit normal port contracts and input edges, plus `stream_outputs` for incremental ports.
Native workflow inputs can carry the same handle directly. Native receivers call
`policy.invoke_with_sink(id, arguments, context, sink)` to forward emissions with backpressure
and receive terminal results. Prepared internal engines retain their normal node validation; the Flow
wrapper does not add a second output-validation layer. Native callbacks are responsible for honoring
their declared contracts. Externally transported values are checked at the process boundary.
`invoke` drains and discards emissions. Both entry points retain ordinary invocation
limits, cancellation, and context isolation. Prepared Event bodies use the existing owned invocation
lifecycle and return no terminal outputs. Resource requirements (implicit scope frames or unresolved
stdin ownership) are checked when invoked, rather than preventing construction or transport.
`FlowValue::from_flow(flow)` wraps an already prepared native `Flow` without serializing it.
When authored inputs must form a callable collection, the generic `builtin.object` node assembles
`Map(Flow)` fields without Serde or CEL; the map is ordinary input data, not a registry of graph IDs.
Nested object construction can attach caller-owned metadata to capabilities without serializing them.
The Agent accepts separate `Map(Flow)` tools and plain `Map(Object)` tool properties. Provider factories
may declare capability provenance through `NodeFactory::WithFlowBindings`: `Child` exports a prepared
binding, `Input` forwards incoming provenance, and `Object` prefixes it with native field names. The
compiler follows these facts across Call and container boundaries and binds static children directly
to explicitly authored `builtin.router` nodes. `NodeFactory::BoundSubgraph` declares the compiled
binding names separately from config-owned Flow parameters; `GraphRelations::static_binding` keeps
these children out of config projection. Router owns fixed `routes` and a writable node-local
`enables` subset, selects one child, and reuses Call's invocation implementation. There is no dispatch
placeholder or compiler expansion into per-route Call nodes.
See [tool composition](workflows.md#configured-flow-tools) for the authoring and state contracts.

Definition identity is shared prepared metadata: `PreparedSubgraph::origin` and `SubgraphOrigin`
are public through the existing `mf_runtime` entry point, alongside the other subgraph metadata.
`Fixed` holds an established `FlowOrigin`; `Deferred` shares the preparer's write-once workflow
identity until execution-mode resolution completes. `origin()` materializes either form when ready;
cloning a deferred origin retains the same identity source, not a new invocation owner.

Callable capabilities are runtime-only. Business JSON serialization, including a Flow nested in a
collection, fails rather than serializing executable code. Debug/snapshot projection is safe and
opaque. JSON deserialization cannot produce a Flow, and JSON defaults/environment bindings cannot
supply one. Flow-valued fields initially retain dynamic generated execution rather than claiming
certified direct-transfer support.

### Typed generation opt-in

A provider can opt a named value into certified field access and borrowed validation with `#[value(typed)]`.
Only the runtime's owned scalar, collection, and top-level optional codecs qualify. Custom field codecs
retain dynamic execution. `TypedNodeValue` exposes tuple decomposition/construction helpers, so generated
code does not need public struct fields.

Export a configuration constructor returning `TypedTaskHandle<impl TypedTaskNode<Input = I, Output = O>>`.
Construct the handle with `TypedTaskHandle::new`, an ordinary empty-port metadata value, and a
`TypedConstructor` naming the provider package and exported item path. Its ordinary registered factory
returns `Ok(handle.prepared())`. Both handles share one initialized executor; fallback never calls
another factory. The prepared metadata records the optional generation declaration.

Set the constructor's `context_free` flag only when business logic does not read context outputs.
A matching Rust representation does not authorize skipping business validation. The first version
certifies only runtime-owned codecs and still validates all produced fields before successor calls.
Missing generation support leaves dynamic providers unchanged. Exhaustive `NodeMetadata` literals must
include `typed_generation: None`; constructors and literals using `..Default::default()` need no change.

### Generated typed segments

The planner keeps existing execution domains and identifies maximal eligible serial task chains.
Direct internal transfer requires required ports, the same certified Rust representation, unchanged
resolved output descriptors, and a single remaining observer. Unconnected optional fields keep their
ordinary omission semantics; connected optional fields currently use dynamic conversion.

Build inspection records one deterministic fallback reason per data connection. Reasons include
missing provider support, context reads, unproven refinement, observed outputs, optional bindings,
different Rust representations, domain boundaries, and multiple predecessors. Fan-out, joins,
stream/event execution, nested bodies, and custom-runner context inspection stay dynamic. A connection
whose output is also selected by the workflow or read by a condition cannot consume the only owned copy.

### Generated invocation lifecycle

Generated domain bodies bind to the existing `FlowRuntime` scheduler and share prepared task instances
with their dynamic adapters. `execute_generated_position` uses the ordinary dependency checks,
node observations, failure phases, and scope-effect publication. Runtime payload snapshot capture
selects the domain's prepared dynamic fallback; scoped execution also keeps its existing dynamic path.

A provider invocation must call `GeneratedNodeResult::typed(&result)` before decomposing intermediate
outputs. This borrows and validates every field, including unused descendants, before recording
presence or calling a successor. `GeneratedNodeResult::encoded(result)` performs ordinary encoding at
an exit. Prepared refinements not certified by direct transfer remain dynamic. Internal presence
records are not context-readable payloads: generation must exclude every output observer before moving
an owned field. Explicit skips and unexpectedly missing dependencies keep their ordinary semantics.

### Build inspection and generated contracts

`generate_artifacts` emits one module with fixed bindings, immutable execution layouts, and task or
stream preparation. It also returns native inspection and typed-plan data. `CodegenOptions::default()`
enables eligible typed segments; `preserve_intermediate_outputs` retains values for custom-host context
inspection. The linked-provider build records eligible segments and fallback reasons in
`OUT_DIR/typed-fast-paths.json`. Both options use the same fixed layouts and provider instances; neither
runs a compiler or inference at startup.

Generated constructors receive the existing configured JSON. Target Rust compilation proves each
constructor's field tuple types and exact port names against the build-time contract. Launch compares
provider declarations before dispatch, then attaches the compiler-proved port types instead of rerunning
derivations. Checks cover ports, bindings, stdin ownership, context references, and typed generation
metadata. These build-time records are separate from the
embedded inspection manifest. Provider changes regenerate them through Cargo's ordinary dependency tracking.

### Struct-defined inputs

Use the runtime's `NodeValue` derive to declare input ports and decode their values from one owned struct:

```rust
use mf_runtime::{NodeValue, NodeValues, ValueRef};
use std::collections::BTreeMap;

#[derive(NodeValue)]
struct RequestInputs {
    url: String,
    headers: Option<BTreeMap<String, String>>,
    body: Option<ValueRef>,
    #[value(rename = "request.path")]
    path: Option<String>,
}

let ports = RequestInputs::ports();
let request = RequestInputs::from_values(NodeValues::from([
    ("url".into(), "https://example.test".into()),
]))?;
```

The derive delegates field decoding and diagnostics to runtime helpers. Supported owned fields are
`bool`, `i64`, `u64`, `usize`, `f32`, `f64`, `String`, `ValueRef`, `Nullable<T>`, `Shared<T>`,
recursive `Vec<T>` and `BTreeMap<String, T>`, and top-level
`Option<T>`. Numeric codecs allow implicit conversion only when the value is exactly representable in the target type.
`Option<T>` permits omission but retains T's port descriptor: omitted `Option<String>` becomes `None`,
explicit null is rejected, and supplied null for `Option<ValueRef>` becomes `Some` containing null.
Collection elements cannot be optional, and nested `Option` fields are unsupported.

Named-field structs support generics and type aliases. Tuple/unit structs, enums, and borrowed fields are
unsupported. Field names define port names; raw identifiers omit their `r#` prefix. Use
`#[value(rename = "port-name")]` for exact names, including punctuation. Empty and duplicate names fail
compilation. Value attributes are independent of Serde attributes. Flattening is unsupported.

The derive is re-exported by `mf-runtime`; providers do not need a separate macro dependency. A renamed
runtime dependency requires `#[value(runtime = "::runtime_alias")]` on the struct. Use
`#[value(runtime = "crate")]` when deriving within the runtime crate itself.

`decode_input`, `reject_unknown_inputs`, `InputField`, and `InputValue` support manual input contracts. Their declarations and
decoders must agree on accepted names, requiredness, and value types. Errors retain typed mismatches;
`InputDecodeError::pointer()` adds the escaped port name to its nested path. Shared `ValueRef` payloads
remain shared during decoding, including collection descendants; owned strings and typed containers may allocate.

### Defaults, nullable values, and deferred payloads

Use `#[value(default)]` to call the field type's `Default` implementation, or
`#[value(default = "default_limit")]` to call a zero-argument function. Defaults apply only
when the binding is absent. Supplied nulls and invalid values still pass through the strict
field codec. Defaulted ports are optional; a `NodeValue` contract shares that optional declaration
in both directions, and encoding still emits the field's actual value. `NodeInputs` accepts the
same attributes as `#[input(default)]`; `NodeOutputs` has no decoding defaults.
Defaulted fields keep dynamic conversion at typed segment boundaries, including when unconnected,
so generated execution cannot bypass their default functions.

`Nullable<T>` is either `Nullable::Null` or `Nullable::Value(T)`. A direct `Nullable<T>` field
is required. Use `Option<Nullable<T>>` to distinguish all three states:

| Rust field value | JSON binding |
| --- | --- |
| `None` | Missing |
| `Some(Nullable::Null)` | Explicit `null` |
| `Some(Nullable::Value(value))` | Supplied value |

Nullable values also work inside lists and maps. Their descriptor is `{"nullable": <T descriptor>}`;
`Option<T>` continues to describe omission independently of nullability.
Use `Nullable::Null` for JSON null: `Nullable::Value` wrapping a null-producing value is rejected
during encoding and typed validation, keeping dynamic and direct transfer behavior consistent.

`u64`, `usize`, and `f32` use the `uint`, `usize`, and `float` descriptors. Numeric codecs accept integer or floating JSON numbers only when conversion preserves the stored numeric value.
Unsigned codecs reject negative values, fractions, negative zero, and out-of-range values. `usize` checks the target's range.
`f32` requires exact single-precision representation: `42` and `42.0` work, while `16777217` and a JSON `0.1` do not.
`f64` accepts integers with at most 53 significant binary digits; larger powers of two can still be exact.
Floating-to-integer bounds use exclusive upper limits to reject saturation at `i64::MAX` and `u64::MAX`.
Float encoding rejects infinity and NaN and preserves negative zero; converting negative zero to an integer is rejected.
Graphs retain checked numeric connections when exactness depends on the value. Different Rust representations still
use dynamic decoding. These codecs and nullable values remain certified for matching typed generation.

`Shared<T>` keeps the original immutable `ValueRef` and validates T's wire descriptor without
constructing T. Inspect `value()` and apply node-specific size or resource limits before calling
`decode()`. `into_value()` and output encoding retain the same payload identity. Construction and
encoding do not call T's decoder. Broad object and enum descriptors validate shape only; their strict
field/variant checks happen during the explicit `decode()` call and can still fail. A shared payload
is certified for typed generation only when T has a runtime-certified codec.

```rust
use mf_runtime::{NodeValue, Nullable, Shared};

fn default_limit() -> usize { 100 }

#[derive(NodeValue)]
struct Request {
    #[value(default = "default_limit")]
    limit: usize,
    label: Option<Nullable<String>>,
    rows: Shared<Vec<String>>,
}

fn process(request: Request) -> Result<Vec<String>, mf_runtime::TypeMismatch> {
    if request.rows.value().as_array().unwrap().len() > request.limit {
        return Ok(Vec::new());
    }
    request.rows.decode()
}
```

### Enum value codecs

Derive `NodeEnum` for closed string enums and internally tagged enums used as fields or collection
elements. `NodeEnum` implements `InputValue`, `InputField`, and `OutputValue`; put the enum inside a
named `NodeValue`, `NodeInputs`, or `NodeOutputs` struct to declare node ports.

```rust
use mf_runtime::{NodeEnum, Nullable};

#[derive(NodeEnum)]
enum Mode {
    #[value(rename = "fast")]
    Fast,
    #[value(rename = "safe")]
    Safe,
}

#[derive(NodeEnum)]
#[value(tag = "kind")]
enum Command {
    #[value(rename = "stop")]
    Stop,
    #[value(rename = "run")]
    Run {
        mode: Mode,
        #[value(default)]
        retries: usize,
        label: Option<Nullable<String>>,
    },
}
```

`Mode::Fast` encodes as `"fast"`; `Command::Stop` as `{"kind":"stop"}`. Named variant fields
appear beside the tag. Without `rename`, the wire name is the Rust variant or field name.
Unknown variants, missing/invalid tags, unknown fields, and invalid payloads fail with JSON Pointer
paths and typed sources. String enums use the broad `String` descriptor; tagged enums use `Object`.
Tuple variants, untagged/adjacently tagged representations, empty or duplicate names, and tag/field
name collisions are rejected at compile time. Use `#[value(runtime = "::runtime_alias")]` for
renamed dependencies. Enum codecs retain dynamic execution.

### Struct-defined outputs

Use `NodeValue` to declare output ports and encode their values from one owned struct:

```rust
use mf_runtime::{NodeValue, ValueRef};
use std::collections::BTreeMap;

#[derive(NodeValue)]
struct ResponseOutputs {
    status: i64,
    headers: BTreeMap<String, String>,
    body: ValueRef,
    #[value(rename = "response.label")]
    label: Option<String>,
}

let ports = ResponseOutputs::ports();
let outputs = ResponseOutputs {
    status: 200,
    headers: BTreeMap::new(),
    body: ValueRef::null(),
    label: None,
}.into_values()?;
```

Output fields support the same owned scalar and recursive collection types as inputs. Required fields
always produce a value. `Option<T>` declares an optional port: `None` omits the output, while
`Some(ValueRef::null())` produces JSON null. Omission does not mark an output as skipped; branch nodes
must declare explicit skips in the task result. Non-finite `f32` and `f64` values fail encoding, including inside
collections, rather than becoming null. Finite floating values retain their representation, including negative zero.

The derive supports named-field structs, generics, type aliases, raw identifiers, and
`#[value(rename = "port-name")]`. Empty and duplicate names fail compilation. Use
`#[value(runtime = "::runtime_alias")]` for a renamed runtime dependency, or
`#[value(runtime = "crate")]` within the runtime crate. Value attributes are independent of Serde.
Tuple/unit structs, enums, borrowed fields, optional collection elements, and nested `Option` are unsupported.

`NodeOutputs`, `OutputField`, `OutputValue`, and `encode_output` also support manual output contracts.
Declarations and encoders must agree on names, requiredness, and JSON types. `OutputEncodeError::pointer()`
adds the escaped port name to nested failures and preserves the typed error source. Providers can
classify checked, recoverable domain failures with `NodeBusinessFailedSnafu` and a typed boxed source.
Packed tool calls may encode these failures as business results; ordinary task execution still fails.
Do not use this classification for cancellation, runtime/resource failures, output contracts, or
unknown plugin errors. This keeps provider error types in their owning crates without teaching the
runtime or Router about individual providers.

Encoding shared
`ValueRef` fields and collection descendants retains payload identity without an intermediate Serde tree.

### Typed task execution

Implement `TypedTaskNode` to receive an input struct and return an output struct. The runtime owns
conversion in both directions and wraps the provider as an ordinary task executor:

```rust
use mf_runtime::{
    ExecutionContext, NodeBuildError, NodeExecutionError, NodeValue,
    NodePorts, PreparedNode, TypedNodeResult, TypedTaskNode, ValueRef,
};

#[derive(NodeValue)]
struct EchoInputs {
    input: ValueRef,
}

#[derive(NodeValue)]
struct EchoOutputs {
    value: ValueRef,
}

struct Echo;
impl TypedTaskNode for Echo {
    type Input = EchoInputs;
    type Output = EchoOutputs;

    fn execute(&self, input: EchoInputs, _: &mut ExecutionContext)
        -> Result<TypedNodeResult<EchoOutputs>, NodeExecutionError>
    {
        Ok(EchoOutputs { value: input.input }.into())
    }
}

fn factory(_: serde_json::Value) -> Result<PreparedNode, NodeBuildError> {
    PreparedNode::typed_task(Echo, NodePorts::default())
}
```

`TypedNodeResult<O>` carries typed outputs, explicit skipped names, and an optional loop summary.
`NodeResult` remains the dynamic result type with map outputs. Converting an output struct with `.into()`
creates a result with no skips or loop summary; construct `TypedNodeResult` explicitly when needed.

Pass ordinary `NodeMetadata` when the factory supplies output derivations, context references, or stdin
requirements. The typed constructor preserves those fields and requires empty input and output declarations;
even matching hand-written ports return `NodeBuildError::ConflictingInputDeclarations` or
`ConflictingOutputDeclarations`. Register the factory with the existing `NodeFactory::Plain` or
`NodeFactory::Subgraph` contract.

Input and output declarations always come from their value contracts. `TypedTaskNode::output_ports`
has been removed. Keep type evidence separate in `NodeMetadata.output_derivations`: use literal or forwarding
evidence where available, or `OutputDerivation::known_type` for a type proven by a prepared body. Known types
must narrow a declared output type and cannot add or rename ports or change requiredness. The compiler resolves
these facts after reflection, and runtime publication validates values against the resolved types.

Typed tasks run through the same dependency resolution, skip rules, input checks, output publication,
and context boundaries as dynamic tasks, including in stream task domains. Input conversion failures
retain `InputDecodeError` through `NodeExecutionError::InputDecode`; output conversion failures retain
`OutputEncodeError` through `NodeExecutionError::OutputEncode`. Encoding completes before any outputs
are published. Provider business errors keep their existing plugin error chain. Typed event and stream providers
receive decoded inputs and return or emit only their associated output types. Runtime adapters own their boundary
conversion and use the same source-bearing input/output errors.

`execute_typed_task` exposes the same conversion and invocation for providers retaining a dynamic
`TaskNode` entry point. It does not schedule work or publish outputs. Iteration uses this function to
preserve direct dynamic callers while its factory uses typed preparation. `mfn_core::IterationInputs`
contains the shared `items` payload and `IterationOutputs` contains collected `results`. Callers can qualify
`TaskNode::execute` for map inputs/results or `TypedTaskNode::execute` for structs. Its reflected output declaration
remains stable; separate type evidence depends on its body and error policy.

To migrate an existing typed task, derive `NodeValue` on its input and output structs, set their associated types, return
`TypedNodeResult<Self::Output>`, and remove factory-supplied output ports. Keep existing derivations and
other metadata. The [identity provider](../crates/builtin-nodes/core/src/identity.rs) demonstrates shared-value
forwarding; [Iteration](../crates/builtin-nodes/core/src/iteration.rs) demonstrates body-dependent output refinement.
Providers such as `builtin.code` whose port names depend on configuration continue to use `TaskNode`,
`NodePortContract`, and `PreparedNode::new` with empty-port metadata.

### Dynamic task execution

Implement `TaskNode::execute(inputs, &mut ExecutionContext)` and return `NodeResult`. Tasks can read
declared outputs through `ctx.output("source.value")`. `ContextValue` distinguishes a produced JSON value from
`Skipped`; unavailable outputs, including reads before production and unexpected omissions, are errors. Reference
declarations support compile-time dependency checks; the context does not enforce a runtime read whitelist. The runtime
publishes results only after successful execution and starts with fresh context for each run.

`Inputs` and `Outputs` are standard `BTreeMap<String, ValueRef>` values. A `ValueRef` owns an
immutable JSON value; cloning it shares its payload and descendants. Convert JSON explicitly with
`.into()` when constructing outputs, for example `Outputs::from([("value".into(), json!(42).into())])`.
Read values through `as_*`, indexing, `pointer`, or `kind()`. `serde_json::to_value(&value)` creates
an owned JSON value when an external API requires one; serialization otherwise reads shared data directly.
Nodes forwarding an input should move or clone its handle. New arrays and objects can reuse child
handles with `ValueRef::array` and `ValueRef::object`. Context outputs remain available within their
execution scope.

Data observation is opt-in: attach a `SnapshotRecorder` callback to an `ExecutionContext` or
`StreamOptions.snapshots`. Ordinary execution retains current bindings without notifications.
The handle only delivers current `SnapshotEvent` values; encoding and history belong to the caller.

For export in either execution mode, connect the callback to
`mf_telemetry::capture::SnapshotPublisher` and finish publication after execution.
The publisher keeps only sink lifecycle and diagnostics; it sends complete redacted
node values without a dictionary. Historical roots and Loop/Iteration scope paths
are retained by the observation receiver. Equal completed states can reuse their root;
`Started` and `Emitted` remain separate history entries. Capture diagnostics are
separate from business results. See [snapshot capture](observability.md#shared-snapshot-capture).

The runtime calls the task's single execution method. Loop assignment and exit use engine-owned scope
operations; publication remains validated by the runtime. A Loop body has its own output scope for
every pass. Context references inside that body resolve within the scope, including `%loop` outputs,
and still require an explicit ancestor dependency.

Keep output names local in node results. Runtime publication qualifies them with the instance ID. Explicit skipped names must be declared non-required outputs and cannot also be produced. A scheduler-skipped node propagates skipping through every output, including required ones. Context references alone never activate or skip a node.

Qualified output IDs must be unique. Both compiler validation and direct `mf_compiler::build_flow` construction reject collisions such as node `a.b` / output `c` and node `a` / output `b.c`, including optional outputs.

The shared executor checks every produced JSON value against its declared output type before publishing the node's result,
even when no downstream edge reads that port. It checks each bound input against its declared type before invoking an
active node. Nested list and map errors include a JSON Pointer path. A skipped node is not type-checked, and an
unexpectedly missing dependency remains an error before skip or type checks. Use `ValueType::Any` when a port legitimately
carries multiple JSON types; a specific declaration must match every produced value.

## Prepared execution nodes

`PreparedNode::new(task, metadata)` reflects `NodePortContract` and accepts metadata with empty ports.
Use `PreparedNode::typed_task`, `typed_event`, or `typed_stream` for struct-defined execution contracts. Low-level `from_parts(execution, metadata)`
assembles an existing `NodeExecution` and metadata without reflection. It supports prepared assembly and validation
fixtures; provider factories use the reflecting constructors. `FlowNode::new(id, prepared)` binds the definition
identity. Compiler preparation
resolves the metadata before execution. Both in-memory execution and generated runners build a prepared `Flow`
and run it through `FlowRuntime`. The compiler partitions a DAG into synchronous domains before execution: tasks in one
domain run serially, while independent ready domains can run concurrently up to
`RuntimeOptions.max_parallel_domains` (four by default). Fan-in waits for all predecessor domains. Results and
context effects become visible to dependent domains only after validation and commit. Within Loop and Iteration
scopes, domain dispatch stays serial in topological order so scope writes and exits retain their defined order;
Iteration still parallelizes separate items through that same bounded worker pool. Workers waiting for nested item work
help execute queued pool jobs on their existing thread, so nested Iteration work shares the configured worker bound.

## Builtin contract boundaries

Identity, Constant, and Iteration use `NodeValue` bags with `TypedTaskNode`. Constant retains its
configured literal output refinement, and Iteration retains its body-dependent result refinement.
Batch and Readline use `NodeValue` conversion at their event and stream boundaries: Batch reflects
`List(Any)` before collection inference, and Readline preserves its optional non-null string path and
conditional stdin ownership.

Identity advertises certified generation through the exported `prepare_identity` constructor.
Its executor and struct fields remain private. Required sole-consumer Identity chains can move
`ValueRef` fields directly; configured refinements and observers retain dynamic fallback.

IfElse branch names, Loop variables, and Code input/output names depend on configuration. These
providers retain dynamic port declarations and execution instead of manufacturing fixed Rust structs.
Event, stream, and nested-scope execution retain the existing dynamic scheduler contracts.

## Migrate an existing plugin

- Replace `impl Node` with `impl TaskNode`. Keep one `execute` implementation taking inputs and a
  mutable context. Convert ordinary output maps with `.into()` to return `NodeResult`.
- Move port declarations, output derivations, and context references into the factory's `NodeMetadata`.
- Return `PreparedNode` from factories and register them through `NodeFactory::Plain` or
  `NodeFactory::Subgraph`. Static input/output fields on `NodeRegistration` have moved into metadata.
- Construct container nodes with their prepared body. Remove declaration objects and `with_subgraph`
  methods that previously replaced them after construction.
- Rebuild the plugin and consumers against the same runtime package identity.

## Combined Task and Stream execution

Use `TypedTaskStreamNode` when one operation produces optional incremental values and a final Task result.
`PreparedNode::typed_task_stream` reflects its associated `Input`, `Output`, and `Emission` contracts.
Terminal fields remain in `metadata.ports.outputs`; incremental fields are in `metadata.stream_outputs`.
The compiler rejects empty or duplicate port names and requires distinct names across terminal and
incremental outputs before execution. Dynamic providers use `TaskStreamNode` and
`NodePortContract::stream_outputs` with `PreparedNode::task_stream`.

```rust
use mf_runtime::{
    ExecutionContext, NodeExecutionError, NodeValue, TypedEmitter, TypedNodeResult,
    TypedTaskStreamNode,
};

#[derive(NodeValue)]
struct Request { count: usize }
#[derive(NodeValue)]
struct Reply { total: usize }
#[derive(NodeValue)]
struct Increment { delta: usize }

struct Count;
impl TypedTaskStreamNode for Count {
    type Input = Request;
    type Output = Reply;
    type Emission = Increment;

    fn execute(
        &self,
        input: Request,
        _: &mut ExecutionContext,
        emitter: &mut TypedEmitter<'_, '_, Increment>,
    ) -> Result<TypedNodeResult<Reply>, NodeExecutionError> {
        if emitter.is_connected() {
            for delta in 0..input.count {
                emitter.send(Increment { delta })?;
            }
        }
        Ok(Reply { total: input.count }.into())
    }
}
```

One invocation calls this entry point once. Returning without an emission is valid, even with a connected sink.
`NodeExecution::as_task_node` and `into_task_node` also accept combined executors; terminal-only adaptation
uses a discard sink and never allocates an unread receiver. `TaskStreamExecutor::execute_with_sink` accepts
an explicit `EmissionSink` for direct incremental consumption. The default `TaskNode::execute_with_sink`
keeps ordinary task behavior; combined executors override it to use the same validated emitter. Required stream fields constrain each actual
emission, not how many emissions an invocation produces.

Containing nodes can use `PreparedSubgraph::streaming` with declared stream ports and a sink-aware body.
Its `execute_in_context` path uses a discard sink; `execute_with_sink` forwards through the caller's
borrowed sink. Loop uses this path for explicit child stream exports, including nested Loops.
`ExecutionContext::execute_task_stream` returns the optional Loop summary after publishing the terminal
result so native observation can preserve the container's completion facts.

Every attempted emission is encoded and validated even when discarded. `is_connected()` allows providers
to skip constructing incremental values. Use `?` to propagate send errors, or explicitly handle a
recoverable error before continuing. A terminal result is returned directly and is never
reconstructed by collecting deltas. Existing pure producers keep their exclusive mutable state contract;
combined executors use the Task `Send + Sync` ownership contract.

Typed emissions use the ordinary `NodeExecutionError::OutputEncode` conversion path. Actual output
contract violations use shared `WorkflowRunError` variants, and sink failures retain their `StreamError`.
There is no separate emission error type or remembered-error state. Cancellation is checked at
invocation boundaries, and a failed native stream instance remains failed.

### Consume native Stream outputs

Connect incremental ports through ordinary graph edges or select them in workflow `outputs`. Streaming
execution assigns increments their own message domain while terminal values remain in the input domain.
One consumer cannot implicitly join values from different domains. Selected workflow outputs can span
domains; each delivered record contains only its domain's selected fields.

Use the prepared Stream instance's existing delivery API:

```rust
let instance = prepared.start()?;
while let Some(delivery) = instance.receive()? {
    handle_output(delivery.output());
    delivery.acknowledge()?;
}
let summary = instance.join()?;
```

Acknowledgment releases the pending message. Hold the delivery while consuming its values to preserve
backpressure. Cancellation or receiver drop interrupts blocked producers. Required emission fields apply
to actual records; returning without an emission does not invent a value or invocation event.

Unconnected incremental ports use the discard sink and reserve no unread receiver. Providers can check
`is_connected()` to avoid incremental construction. Finite execution and isolated Task adaptation return
the final Task result normally. There is no runtime publisher context or separate live-output protocol.

The compiler resolves message ownership before binding a `StreamProgram`. Standalone runners generate
fixed functions for inputs, message initialization, domain execution, and output selection. Hosts using
in-memory preparation bind equivalent functions once during preparation. `mf-runtime` receives executable
bindings and scheduling layouts. Ownership analysis remains local to preparation; source and selected
channel queries read the final program directly. Descriptive dependency/output tables are absent from
runtime state. Emission records retain only their output contract. Port validation and observation remain
runtime contracts, independent of the compiled graph wiring.

## Workflow observation context

Observed execution activates the workflow's OTel context and a node span around dependency resolution, invocation, and output publication. A node using an application-provided OTel tracer can create child spans through the current context without changing its execution interface. The runtime does not install a global provider or configure a plugin's tracer. Threads created by plugins require explicit context propagation.

Lifecycle events are emitted by the runtime independently of plugin diagnostic logs. Plugins continue to return values and explicit skipped ports normally; the runtime records success only after validating and publishing those results. See [observation contracts](observability.md) for provider ownership, failure phases, and a runnable SDK example.

## Event execution contract

`PreparedNode::new(task, metadata)` selects `NodeExecution::Task`.
`PreparedNode::event(state, metadata)` selects `NodeExecution::Event`. Event providers implement
`EventNode` and `NodePortContract` for dynamic contracts. Fixed providers implement `TypedEventNode` and prepare
with `PreparedNode::typed_event`; they do not implement `ports()`, `EventNode`, or a task adapter themselves.

Use `prepared.execution.as_task_node()` to borrow a task executor or
`prepared.execution.into_task_node()` to take ownership of it. Both accept combined Task/Stream execution and return `None` for pure event and stream execution.
The consuming conversion moves only the execution field, leaving `prepared.metadata` available.

`EventNode::on_event` receives `Input`, `Timer`, or `UpstreamClosed` and returns zero or more complete
emissions with a `TimerUpdate`. `EventContext.now` is monotonic elapsed time.
Event state requires `Send`; mutable access is exclusive and
`Sync` is not required.

`TypedEventNode::on_event` receives `NodeEvent<Self::Input>` and returns `EventEffects<Self::Output>`.
`NodeEvent<I = Inputs>`, `EventEmission<O = Outputs>`, and `EventEffects<O = Outputs>` retain their existing dynamic
defaults. Runtime decoding applies only to input events; timers and upstream close do not require invocation fields.
All emissions are encoded before an event callback returns effects to the scheduler. Batch metadata, skips, loop
summaries, and timer updates are preserved. `EventEffects<O>::default()` does not require `O: Default`.
`buffered_items` is forwarded to the same provider state. `execute_typed_event` supports direct state invocation with
dynamic events using the same conversion boundary.

Oneshot preparation accepts ordinary and combined task nodes and rejects pure event or stream nodes with their definition IDs. Direct callers
of the low-level task helper convert a prepared `FlowNode` with `into_task()` first. Normal `mf_compiler::build_flow` callers and
generated oneshot runners pass a task Flow to `FlowRuntime`; streaming preparation keeps the same Flow graph and
uses the runtime's stream lifecycle and message-domain scheduler.

## Startup input and resource declarations

Top-level initial nodes in schema `2026-10-03` expose their prepared input ports as workflow parameters.
Invocation values use flat `node.port` keys; standalone runners accept `--node.port VALUE`.
Preparation reflects input/output contracts and does not need invocation values. Required flags and type
descriptors retain their ordinary port meaning. `WorkflowArguments::from_json` rejects duplicate keys and
limits JSON arguments to 1 MiB; `WorkflowInputSchema` validates the complete object before dispatch.

`NodeMetadata.stdin` optionally declares exclusive `StdinRequirement::Always`, or
`StdinRequirement::UnlessInput("path".into())` for a source whose optional input selects a file.
A data-bound conditional input removes its stdin requirement. Otherwise validated startup arguments determine
whether stdin is needed. Resource discovery uses metadata for built-in and external providers alike;
preparation does not acquire business inputs. Launchers use `WorkflowInputSchema::stdin_owner` and
`validate_stdin` to reject missing resources or competing active consumers before execution.

## Incremental stream producers

`PreparedNode::stream(producer, metadata)` selects `NodeExecution::Stream`. Implement `StreamNode`
when one input needs to produce many outputs incrementally, such as reading lines from a file. Dynamic
producers also implement `NodePortContract`. Fixed producers implement `TypedStreamNode` and prepare through
`PreparedNode::typed_stream`, which reflects its execution-associated types automatically.
The instance owns the producer, which requires `Send` and exclusive mutable access, without `Sync`.

A typed producer receives `Self::Input` and a borrowed callback accepting `TypedNodeResult<Self::Output>`.
Call `emit(Output { ... }.into())?` for each result. The runtime decodes inputs before invoking business logic and
encodes every field before forwarding an emission through the existing bounded `Emitter`. This includes fields
with no downstream observers. The callback retains ordinary backpressure and error propagation; it cannot outlive
its invocation. A valid earlier emission may precede a later failure, preserving incremental semantics.

```rust
impl StreamNode for Expand {
    fn execute(
        &mut self,
        inputs: Inputs,
        _context: &mut ExecutionContext,
        emitter: &mut Emitter<'_>,
    ) -> Result<(), NodeExecutionError> {
        for value in inputs["items"].as_array().expect("validated list input") {
            emitter.send(Outputs::from([("item".into(), value.clone())]).into())?;
        }
        Ok(())
    }
}
```

Each `Emitter::send` validates one `NodeResult` and waits until the node's pending queue has capacity.
Success transfers the result to the runtime; downstream processing can finish later. The queue limit
is `execution.limits.max_pending_messages`, defaulting to 64. A producer can emit more total results
than this limit. The emitter is borrowed for one invocation and cannot be cloned or retained afterward.
Factories validate configuration and reflect input/output contracts; file access and other business operations belong
in `execute`. The [external line-producer fixture](../crates/mf-compiler/tests/fixtures/multi-nodes/src/line_producer.rs)
shows file reading with this contract.

The runtime lazily starts one dedicated worker for each producer that executes, then reuses that worker
and producer state across inputs. These workers are separate from the shared domain and Iteration worker pool
controlled by the lower of `execution.limits.workers` and `RuntimeOptions.max_parallel_domains`, so a blocked send
cannot consume the worker needed to drain its output.
Producer thread count is bounded by the graph's stream-node count. Timers remain coordinator-owned.

An invocation retains its input frame and may read declared ancestor outputs through its context.
Its emissions start a new message domain with FIFO order. Later inputs wait for that invocation to
return. Returning without sending emits no message. Closing workflow input waits for admitted
invocations, queued emissions, downstream close handling, and final sink acknowledgements.

Failure or dropping an unfinished instance wakes blocked sends with an error and prevents further
publication. Invalid emissions fail the instance even if the producer ignores a send error. Cleanup
waits for running producer calls and releases their state and workers. Arbitrary blocking plugin I/O
cannot be interrupted by the runtime; plugins should propagate send errors and return promptly.
Previously delivered outputs remain effective if a later read or operation fails.

Stream producers are supported in streaming workflows using schema `2026-10-03`, including generated
runners. They are rejected in synchronous flows, Loop bodies, and Iteration bodies. Existing task and
event interfaces retain their behavior; downstream exhaustive matches on `NodeExecution` must handle
the new `Stream` variant.

## In-memory streaming instances

`WorkflowDefinition::from_json` validates execution settings after parsing. Direct Serde
deserialization checks the document shape; compilation validates execution settings for definitions
constructed or deserialized by the host.

Schema `2026-10-03` and later infer streaming execution when the graph contains an Event/Stream node
or consumes or selects a combined node's incremental port. Terminal-only combined nodes remain finite.
`execution` configures optional resource limits; there is no mode field. Initial task and stream nodes receive
workflow arguments once; ordinary edges retain their message identity, while producer/event outputs create
a new domain. Node inputs cannot implicitly join different domains. Selected outputs may span domains and
each delivery contains only its own domain's fields. Initial EventNodes require an
activation source, and nested synchronous bodies remain task-only.

Embedded node construction in `mf-compiler` returns `WorkflowBuildError`, preserving configuration and factory error sources.
Generated Cargo builds link the same provider packages and features to determine static executor boundaries.
Provider validation happens before the executable is installed. Launch initializes node state and attaches the
compiled graph tables without constructing a graph. Generated execution functions accept the prepared Flow
and return `WorkflowRunError`. `FlowRuntime` only executes prepared plans. Compiler orchestration helpers expose
preparation and execution failures through separate variants of `WorkflowExecutionError`.

Use `mf_compiler::instantiate_stream` to prepare independent node state and inspect its `plan()`. Pass
`WorkflowArguments` through `StreamOptions.arguments`, or use `start()` when no parameters are required.
Startup validates every argument and required resource before dispatch. Initial producers, including those
behind startup tasks, run on independent dedicated workers. Their contexts retain only values available at
dispatch. Ordinary per-message producer invocations remain serialized.

`builtin.readline` accepts optional string input `path` and emits string output `line`. Supplying a path
reads a regular UTF-8 text file, including through a symbolic link to a regular file. FIFO paths,
directories, devices, and sockets are unsupported. Paths are opened nonblocking and the opened file's
type is checked before reading, so rejecting a FIFO does not wait for a writer. Omission selects stdin,
which continues to accept pipes and terminals. It preserves blank lines and whitespace, strips LF or
CRLF delimiters, and accepts a final unterminated line. It does not parse JSON. Compiled runners disable stdin
and require a file path. Embedding hosts can supply a `TextInput` via `StreamOptions.stdin` or use
`ExecutionContext::set_stdin` for context-based execution.
Factories and interface inspection do not open source files or read stdin. Runtime-owned reads check
cancellation between reads and while waiting for stdin readiness. Nonblocking opens prevent FIFO writer
waits; they do not make regular-file disk I/O interruptible. Application-specific sources use ordinary
`StreamNode` implementations and propagate emitter errors; arbitrary plugin I/O requires cooperation.

Every emitted message has fresh bindings and no per-run or per-frame scheduled-step cap. Frames execute in FIFO order in each domain,
while domains progress independently. `receive` returns a delivery that its sink must acknowledge or fail.
Success waits for all sources and output acknowledgements. Failure stops admission and dispatch, wakes source
waits, suppresses later publication, and waits for started calls before releasing nodes. Dropping an unfinished
instance uses the same cleanup. The ordinary task worker pool remains separate from producer workers.

Limits default to 64 pending messages and four ordinary workers. Preparation reserves one startup frame and
one frame per output domain. Every operator's pending queue has finite message capacity. Pressure propagates back to producer emitters. Payload size and plugin buffers have no byte
quota in this layer.

A custom `StreamClock` must advance monotonically and wake registered instances. Deadline expiry
makes an emission ready; downstream execution remains subject to capacity. Optional snapshot
capture uses the same notification, observation publisher, and receiver-owned history as finite execution. Streaming definitions also compile to standalone JSON Lines runners and support
stream-specific observation. See [streaming runners](compiling.md#streaming-runners).

Run the producer/consumer example with `cargo run -p mf-compiler --example stream` inside `nix develop`.

## Collection type derivation

Use `OutputDerivation::collect_input("items", "item")` when an output collects values from a named
input. Inference wraps its input type as `List(T)` and retains checks for broad element types. It adds
one level to the shared type-depth limit and discards exact-value evidence for the collected array.
The derivation must reference declared ports and fit the output declaration. Runtime publication still
validates every actual emitted value.

## Stream observation

Start a stream observation with `CompiledWorkflow::start_stream_observation` and pass it through
`StreamOptions.observation`. Invocations include run, message-domain, message, node, and nested-scope
identity. Timer and close callbacks have independent invocation identity even without an input frame.

Successful buffering reports zero emissions. Batch emissions carry item count and `size_exceed`,
`timeout_exceed`, or `upstream_closed` metadata. `EventNode::buffered_items` optionally reports a count
without exposing retained values. Transport and export queues remain bounded, and telemetry failures
do not change workflow results or request retries. Terminal events follow drain or failure cleanup.

Programmatic `SnapshotRecorder` callbacks observe node values in both execution modes.
Whole-stream runners support streaming lifecycle and the shared snapshot backend through
`MF_CAPTURE_SNAPSHOTS=1`.

Workflow graph construction is owned by `mf-compiler`: `FlowBuilder::prepare` validates configured nodes and graph connections, then `into_tasks` or `into_stream` produces an executable runtime plan. `FlowBuildError`, `StreamBuildError`, and `WorkflowBuildError` are compiler errors. The runtime binds validated owned or borrowed plans and schedules executors without depending on the compiler. Node factories and their `NodeBuildError` contract remain shared provider contracts in `mf-runtime`.

## Execute a prepared isolated task

`NodeTarget` records retain a compiled task's original resolved inputs, outputs, context references, and
resource contract. Bind a record to the prepared source plan with `bind_flow` or `bind_stream`, then call
`FlowRuntime::execute_target` with qualified `WorkflowArguments` and a separate flat context object.
Execution needs no registry and neither schedules surrounding graph domains nor starts a stream instance.
The dynamic adapter invokes only that task, including when its normal graph path uses typed generation.

`execute_target_with_observation` owns a fresh execution context and an optional observation.
`execute_target_in_context` accepts a caller-owned top-level context for stdin, snapshots, and observation;
it validates values and initializes independent target state before invocation. Runtime options retain
worker limits for composite operations. Inputs and context are revalidated for programmatic callers, and
publication validates all produced outputs before target-port results are collected. Skipped optional ports
are omitted, explicit null remains present, and zero-output tasks return an empty map.

A selected Loop or Iteration runs its complete prepared body with existing scope rules, limits, ordered
results, and error policy. External context injection does not grant additional nested-body visibility.
Body-local nodes and synthetic scope controls cannot be selected as top-level operations.

A selected Task from a stream flow retains its original `execution.limits.workers` ceiling.
Runtime options may reduce that ceiling, and finite-flow callers retain their ordinary configurable
worker limit. The compiled target record carries the stream ceiling and rejects resource-contract drift.

Isolated context contracts compare complete reference IDs and resolved types. Provider diagnostic
labels remain available in metadata but rewording them does not cause binding drift. Every declared
external reference remains required.

`Emitter::send` waits for native queue capacity. Consumer failures, dropped pending deliveries, and explicit
cancellation wake blocked producers. Consumers and hosts own the policy for stalled delivery.

## Register reusable Flow definitions

Packages can expose pure factories returning `WorkflowDefinition` through the runtime catalog:

```rust
use mf_runtime::{DefinitionParseError, WorkflowDefinition};

fn definition() -> Result<WorkflowDefinition, DefinitionParseError> {
    WorkflowDefinition::from_json(include_str!("../workflows/example.json"))
}

mf_runtime::register_builtin_flow!("example", definition);
```

The macro captures the calling Cargo package name. The registry combines it with the local
Flow name as `<package>.<flow>`, so package `my-provider` registers `my-provider.example`.
Local names must be nonblank and cannot contain dots. Different packages may reuse a local name;
duplicate names within one package fail catalog construction.

Hosts construct `BuiltinFlowRegistry::from_inventory()` and look up the complete qualified name.
Catalog construction validates registrations without invoking their factories. The host decides when
to request a definition and handles its typed `DefinitionParseError`. Each provider owns its source
and dependency declarations. Factories must not execute the Flow or perform business I/O.
The catalog exposes definitions independently of compilation and execution.

## Receive and execute passed subgraphs

Declare executable child parameters in your configuration type and register that contract:

```rust
use mf_runtime::{Flow, NodeConfig, NodeFactory};

#[derive(NodeConfig)]
#[serde(deny_unknown_fields)]
struct Config {
    body: Flow,
    fallback: Option<Flow>,
    label: String,
}

// Config::flow_parameters(&config) returns the raw body value and, when present,
// the fallback value. It does not include label or absent optional children.
//
// In NodeRegistration, using the provider's plain and prepared factory functions:
// factory: NodeFactory::Subgraph {
//     scope: Some(SubgraphScope::Host), // or Loop, Iteration, None
//     flow_parameters: Config::flow_parameters,
//     plain,
//     prepared,
// },
```

`NodeConfig::flow_parameters(&Value) -> BTreeMap<String, Value>` extracts executable child values,
keyed by each field's canonical Serde deserialize name (`rename` and `rename_all`). The derive uses
Serde's parsed field metadata directly. It recognizes direct `Flow` and `Option<Flow>` fields;
`PreparedSubgraph` and its optional form use the same extraction path when a provider needs the
callable interface, including manual host callbacks. Optional children that are absent or null are
not extracted. No whole-configuration type schema is generated or persisted.

All ordinary fields remain opaque provider-owned Serde data, including optional values, custom-Serde
types, and named flattened fields in configurations without executable fields. Extraction does not
require `NodeValue`, reflect nested JSON, or infer executable roles from keys such as `definition`,
`body`, or `path`. Ordinary aliases participate in collision checks but do not create child entries.
The derive rejects ambiguous canonical names, executable-field aliases or custom codecs, and combining
flattened fields with executable fields. Required/default and ordinary-field validation occurs in
`Config::from_config`, not in the extraction callback.

Author a declared field as `{"path": "./worker.json"}`, `{"builtin": "my-provider.worker"}`, or
`{"definition": <WorkflowDefinition>}` using the workflow's existing version. Source loading consults
the selected receiving registration, resolves only those fields, and embeds their resolved definitions
for compilation. It never runs node business logic to discover children. Users do not write internal
markers, add a Flow declaration table, or migrate workflow versions.

The prepared factory receives the node ID, resolved configuration, and a
`BTreeMap<String, PreparedSubgraph>`. Inspect the prepared interfaces before executing any work, then
call `Config::from_config(config, children)` to deserialize ordinary fields and inject the executable
Flow fields. Flow objects are not deserialized from source JSON. Required fields need prepared handles;
omitted optional fields become `None`. All supplied children are prepared, even if execution later
selects only one. The plain factory retains ordinary direct-instantiation semantics and can reject a
configuration requiring a prepared child.

Use the map's standard `get`, `keys`, and `values` methods. Each `PreparedSubgraph` already provides
startup `inputs`, terminal `outputs`, `stream_outputs`, and partitioned `input_metadata()`. Inspect
those contracts in your prepared factory; do not execute children during preparation. Return a normal
`PreparedNode` with your own ports and policy. The runtime does not prescribe selector inputs, argument
objects, error envelopes, invocation count, or result aggregation.

Keep business validation and its error types in the owning node crate. Return typed sources through
`NodeBuildError::FactoryFailed`; compiler preparation adds generic node or child-scope context without
recreating node-specific diagnostics. Offline graph planning and description check structure and
lowering contracts, not the complete business configuration. Prepared injection does not reparse a raw
child definition: the original stored configuration reaches the factory with actual prepared handles.
This also applies to Loop, Iteration, and Call; their ordinary business validation is factory-owned.

Compiler-prepared children carry `PreparedSubgraph::relations` with the actual graph's scope contract.
A callable child and a frame-backed child are distinct; a scoped receiver validates the supplied frame
values and state-port links before executing it. Frame inputs and write/exit targets come from these
relationships, not from instruction kind labels. The actual source endpoint is also used for state
refresh after assignments. Directly supplied manual callbacks have no compiled relationship record and
retain their existing caller-defined preparation semantics. These are concrete execution relationships,
not persisted receiving-type schemas or a new factory callback interface.

Callable Flows may separately carry `GraphRelations::root` with their own typed initial values and
assignment targets. Root state does not turn a callable into a frame-backed child: calls still
isolate startup inputs, outputs, and state using the existing invocation boundary. Preparation binds
the root relationships to the executable Flow, and every execution initializes fresh values without
adding an observation scope. Such Flows use serial domains and dynamic publication, preserving native
payloads and sensitivity across updates. Root source and assignment instructions require their
owning invocation and are not exposed as isolated node targets.

A callable body with internal stream edges or Event/Stream operators runs a frozen stream plan
in the caller's execution context. Its interface distinguishes startup-frame selections (one terminal
map after a successful drain) from message-frame selections (incremental packets). Task and TaskStream
executors are shared; each invocation instantiates fresh Event/Stream state from the originally
bound provider and children. There is no per-invocation compilation or provider lookup. Use
`PreparedSubgraph` or `FlowValue` to receive this interface; a typed `Flow` config field specifically
requires synchronous task wiring. Factory-backed `PreparedSubgraph::from_stream_factory` still exposes
all selections as emissions. A body that only forwards TaskStream exports can continue to execute
without subscribing to those exports when the caller requests only terminal results.

Interpreted and generated preparation use the same registered factory and frozen child contracts.
Loop still establishes a fresh scope per pass, and Iteration per item; sharing a factory does not
wrap them as Calls or unify their lifecycle protocols.
